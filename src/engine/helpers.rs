//! Functions for reading the Prometheus results of a cluster in the data
//! context. They know nothing of specific rules; templates name the rules.

use minijinja::{
    Environment, Error, ErrorKind, Value,
    value::{Rest, ValueKind},
};

use super::filters::to_number;

/// `max_items` bounds the lists functions build, such as `product`.
pub fn register(env: &mut Environment<'static>, max_items: usize) {
    env.add_function("rules", rules);
    env.add_function("samples", samples);
    env.add_function("top_across", top_across);
    env.add_function("metric", metric);
    env.add_function("top", top);
    env.add_function("has_metric", has_metric);
    env.add_function("sample_count", sample_count);
    env.add_function("ratio", ratio);
    env.add_function("product", move |first: Value, second: Value| {
        product(first, second, max_items)
    });
}

fn present(value: Value) -> Option<Value> {
    (!matches!(value.kind(), ValueKind::Undefined | ValueKind::None)).then_some(value)
}

fn rule(cluster: &Value, name: &str) -> Option<Value> {
    present(cluster.get_attr("prometheus").ok()?.get_attr(name).ok()?)
}

fn sample_list(cluster: &Value, name: &str) -> Vec<Value> {
    rule(cluster, name)
        .and_then(|rule| present(rule.get_attr("samples").ok()?))
        .and_then(|samples| samples.try_iter().ok().map(Iterator::collect))
        .unwrap_or_default()
}

/// `samples(cluster, 'node_load_15')`: the samples of a rule, or an empty list.
fn samples(cluster: Value, name: &str) -> Value {
    Value::from(sample_list(&cluster, name))
}

/// `metric(cluster, 'cluster_cpu_total', 0)`: the value of a rule with one
/// sample (its last sample), or `default` when the rule has none.
fn metric(cluster: Value, name: &str, default: Option<Value>) -> Value {
    sample_list(&cluster, name)
        .last()
        .and_then(|sample| present(sample.get_attr("value").ok()?))
        .or(default)
        .unwrap_or(Value::from(()))
}

/// `top(cluster, 'node_cpu_utilisation')`: the sample with the highest
/// value, the first one on a tie; none when the rule has no samples.
fn top(cluster: Value, name: &str) -> Value {
    let mut best: Option<(f64, Value)> = None;
    for sample in sample_list(&cluster, name) {
        let value = sample
            .get_attr("value")
            .ok()
            .and_then(|value| to_number(&value))
            .unwrap_or(0.0);
        if best.as_ref().is_none_or(|(highest, _)| *highest < value) {
            best = Some((value, sample));
        }
    }
    best.map(|(_, sample)| sample).unwrap_or(Value::from(()))
}

/// Rule names given one by one or as lists.
fn names(values: &[Value]) -> Vec<String> {
    let mut out = Vec::new();
    for value in values {
        match value.kind() {
            ValueKind::Seq | ValueKind::Iterable => {
                if let Ok(items) = value.try_iter() {
                    out.extend(names(&items.collect::<Vec<_>>()));
                }
            }
            _ => out.extend(value.as_str().map(str::to_owned)),
        }
    }
    out
}

/// `has_metric(cluster, 'a', 'b')` or `has_metric(cluster, ['a', 'b'])`:
/// whether any of the rules has samples.
fn has_metric(cluster: Value, rules: Rest<Value>) -> bool {
    names(&rules)
        .iter()
        .any(|name| !sample_list(&cluster, name).is_empty())
}

/// `sample_count(cluster, 'a', 'b')`: the samples of the rules together.
fn sample_count(cluster: Value, rules: Rest<Value>) -> usize {
    names(&rules)
        .iter()
        .map(|name| sample_list(&cluster, name).len())
        .sum()
}

/// `rules(cluster)`: the Prometheus rules of a cluster, by name.
fn rules(cluster: Value) -> Value {
    let Some(rules) = cluster.get_attr("prometheus").ok().and_then(present) else {
        return Value::from(Vec::<Value>::new());
    };
    let Ok(keys) = rules.try_iter() else {
        return Value::from(Vec::<Value>::new());
    };
    let mut keys: Vec<Value> = keys.collect();
    keys.sort_by(|a, b| a.as_str().cmp(&b.as_str()));
    Value::from(
        keys.iter()
            .filter_map(|key| rules.get_item(key).ok().and_then(present))
            .collect::<Vec<_>>(),
    )
}

/// `top_across(clusters, 'node_cpu_utilisation')`: `{cluster, sample}` for
/// the highest sample of the clusters, the first one on a tie; none when
/// no cluster has a sample.
fn top_across(clusters: Value, name: &str) -> Value {
    let mut best: Option<(f64, Value, Value)> = None;
    for cluster in clusters.try_iter().into_iter().flatten() {
        let sample = top(cluster.clone(), name);
        if sample.is_none() {
            continue;
        }
        let value = sample
            .get_attr("value")
            .ok()
            .and_then(|value| to_number(&value))
            .unwrap_or(0.0);
        if best.as_ref().is_none_or(|(highest, _, _)| *highest < value) {
            let cluster_name = cluster.get_attr("name").unwrap_or_default();
            best = Some((value, cluster_name, sample));
        }
    }
    match best {
        Some((_, cluster, sample)) => Value::from(std::collections::BTreeMap::from([
            ("cluster".to_owned(), cluster),
            ("sample".to_owned(), sample),
        ])),
        None => Value::from(()),
    }
}

/// `ratio(usage, total)`: their quotient, 0 when the total is 0 or missing,
/// none when both are missing.
fn ratio(numerator: Value, denominator: Value) -> Value {
    let numerator = to_number(&numerator);
    let denominator = to_number(&denominator);
    if numerator.is_none() && denominator.is_none() {
        return Value::from(());
    }
    let denominator = denominator.unwrap_or(0.0);
    if denominator == 0.0 {
        return Value::from(0.0);
    }
    Value::from(numerator.unwrap_or(0.0) / denominator)
}

/// `product(clusters, ['cpu', 'memory'])`: every pair `[a, b]`, `a` first,
/// at most `max_items` of them.
fn product(first: Value, second: Value, max_items: usize) -> Result<Value, Error> {
    let not_lists = || Error::new(ErrorKind::InvalidOperation, "product needs two lists");
    let firsts: Vec<Value> = first.try_iter().map_err(|_| not_lists())?.collect();
    let seconds: Vec<Value> = second.try_iter().map_err(|_| not_lists())?.collect();
    let total = firsts.len().saturating_mul(seconds.len());
    if total > max_items {
        return Err(Error::new(
            ErrorKind::InvalidOperation,
            format!("product would have {total} pairs, more than the limit of {max_items}"),
        ));
    }
    let mut pairs = Vec::with_capacity(total);
    for a in firsts {
        for b in &seconds {
            pairs.push(Value::from(vec![a.clone(), b.clone()]));
        }
    }
    Ok(Value::from(pairs))
}

#[cfg(test)]
mod tests {
    use minijinja::context;

    use super::*;

    fn render(source: &str) -> String {
        let mut env = Environment::new();
        register(&mut env, 100);
        env.set_formatter(|out, state, value| {
            if value.kind() == ValueKind::Bool {
                return out
                    .write_str(&crate::engine::filters::display(value))
                    .map_err(|_| Error::new(ErrorKind::WriteFailure, "formatting failed"));
            }
            minijinja::escape_formatter(out, state, value)
        });
        let sample = |node: &str, value: f64| context! { labels => context! { node => node }, value => value };
        let cluster = context! {
            name => "host",
            prometheus => context! {
                cpu => context! { samples => vec![sample("n1", 0.4), sample("n2", 0.9), sample("n3", 0.9)] },
                total => context! { samples => vec![sample("", 8.0)] },
            }
        };
        env.render_str(source, context! { c => cluster }).unwrap()
    }

    #[test]
    fn reads_rules() {
        assert_eq!(render("{{ samples(c, 'cpu') | length }}"), "3");
        assert_eq!(render("{{ samples(c, 'missing') | length }}"), "0");
        assert_eq!(render("{{ metric(c, 'total') }}"), "8.0");
        assert_eq!(render("{{ metric(c, 'missing', 0) }}"), "0");
        assert_eq!(render("{{ top(c, 'cpu').labels.node }}"), "n2");
        assert_eq!(render("{{ has_metric(c, 'missing', 'cpu') }}"), "true");
        assert_eq!(render("{{ sample_count(c, 'cpu', 'total') }}"), "4");
        assert_eq!(render("{{ has_metric(c, ['missing', 'total']) }}"), "true");
        assert_eq!(
            render("{{ rules(c) | map(attribute='samples') | map('length') | list }}"),
            "[3, 1]"
        );
        assert_eq!(
            render("{{ top_across([c], 'cpu').sample.labels.node }}"),
            "n2"
        );
    }

    #[test]
    fn divides_and_pairs() {
        assert_eq!(render("{{ ratio(2, 8) }}"), "0.25");
        assert_eq!(render("{{ ratio(2, 0) }}"), "0.0");
        assert_eq!(render("{{ ratio(none, none) is none }}"), "true");
        assert_eq!(
            render("{{ product([1, 2], ['a']) | list }}"),
            "[[1, 'a'], [2, 'a']]"
        );
        let mut env = Environment::new();
        register(&mut env, 100);
        let error = env
            .render_str("{{ product(range(11), range(10)) }}", ())
            .unwrap_err();
        assert!(
            error.to_string().contains("more than the limit of 100"),
            "{error}"
        );
    }
}
