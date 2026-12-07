# 报告模板编写指南

> 写给交付工程师与平台管理员：如何编写、部署和调试巡检报告模板。从零开始的完整实战见[配置教程](./template-tutorial.md)，设计取舍见[设计文档](./design.md)。

报告模板是一份 YAML，描述报告由哪些积木组成、每个积木从数据上下文取什么数据。字段的完整定义以 [`schemas/report-template.schema.json`](../schemas/report-template.schema.json) 为准，模板可读的数据以 [`schemas/data-context.schema.json`](../schemas/data-context.schema.json) 为准。可以从现有模板入手：复制内置的 [`generic`](../crates/report-template/src/template/builtin/generic.yaml) 或随部署清单下发的 [`customized`](../deploy/templates/customized.yaml) 后修改。

## 部署

平台巡检与集群巡检各带一份报告服务，各有自己的平台模板。平台模板存为报告服务所在命名空间的 `ReportTemplate` 对象（CRD 见 [`deploy/crds/`](../deploy/crds/)），对象名为 `platform.<模板名>`，模板内容在 `spec.source`。集群巡检另有租户模板，见下文「租户模板」。模板名为 1 至 63 个小写字母、数字或 `-`，以字母或数字开头和结尾。示例见 [`examples/report-template.yaml`](../examples/report-template.yaml)。可以用 kubectl/Helm 直接维护这些对象，也可以调用报告服务的模板写接口（见下文「通过接口维护」）。

- `kubectl apply` 或 Helm 更新后，报告服务通过 watch 在数秒内生效，不需要重启。
- 平台默认模板由指针对象 `ReportTemplateDefault/platform` 指定，`spec.template` 为 `{scope: platform, name: <模板名>}` 或 `{scope: builtin, name: generic}`；没有指针，或指向的模板已删除、无法加载时，使用内置 `generic`。租户默认模板优先于它，见下文「租户模板」。通常调用 `PUT /default-template` 设置（见下文「通过接口维护」）。
- `generic` 是内置模板名，同名的平台模板与租户模板会被忽略。它编译进镜像，始终可用：没有平台模板、平台模板从未成功加载，或本地不连接 Kubernetes 启动时，报告仍可用它生成。
- `customized`（依赖 cmft 规则组）不内置，是随部署清单下发的平台模板，见下文「随部署下发」。
- 模板加载失败时保留上一个可用版本继续渲染，`GET /templates` 中该模板状态为 `stale` 并列出问题；从未成功加载的模板状态为 `failed`。
- 报告请求以 `template: {scope, name}` 选择模板（`scope` 为 `builtin`、`platform` 或 `tenant`），未指定时使用默认模板；控制台负责记录巡检任务选用的模板并在请求中带上。

### 随部署下发

[`deploy/templates.yaml`](../deploy/templates.yaml) 中是随清单下发的 `ReportTemplate` 对象，目前只有 `platform.customized`；[`deploy/kustomization.yaml`](../deploy/kustomization.yaml) 以 `replacements` 把 [`deploy/templates/`](../deploy/templates/) 中同名文件的内容填入对象的 `spec.source`（借助一个只在构建时使用、不部署的 ConfigMap），随 `kubectl apply -k deploy/` 一起部署。各环境按需在自己的 kustomize overlay 中调整：

- 不需要：在 overlay 中用 `$patch: delete` 删去该对象；已部署的对象不会因为从清单中删去而被删除，需要 `kubectl delete` 或 `apply --prune`。
- 修改：清单中的辅助 ConfigMap 在清单构建完时已被丢弃，overlay 改不到它。overlay 要照清单的写法自带一个辅助 ConfigMap（`configMapGenerator`，带 `config.kubernetes.io/local-config: "true"` 注解，`files` 为 `customized=<本环境的文件>`）和一条 `replacements`，把它填入 `platform.customized` 的 `spec.source`。
- 新增：放入 `templates/`，在 `templates.yaml` 中加一个对象，在 `configMapGenerator` 与 `replacements` 中各登记一项。

重新 `kubectl apply -k` 会把这些对象恢复成清单中的内容，覆盖经接口或 `kubectl edit` 所做的修改。需要长期保留的修改应写进 overlay；只通过接口维护的模板不要放进清单。巡检 Chart 则只在首次安装时创建 `customized`，此后归用户所有，升级不覆盖。

### 通过接口维护

写接口需要 Nexus 授予 `templates` 的 `create`、`update`、`delete` 权限，设置与取消默认模板需要 `default-template` 的 `update`、`deletecollection` 权限（`DELETE /default-template` 路径中没有对象名，Nexus 按 `deletecollection` 鉴权）（平台路由只有 `global-admin` 这类拥有全部权限的角色，租户路由见下文「租户模板」），请求体的 JSON Schema 见 `schemas/template-*-request.schema.json`。保存前做与预览相同的校验（YAML 结构与表达式语法），不合法时返回 400 与 `issues`，不会写入。变量沿用下文「调试」一节：

```bash
# 新建：name 只能用 1 至 63 个小写字母、数字和 -，返回 201
jq -n --rawfile s template.yaml '{name: "node-load", source: $s}' |
  curl -sH "$AUTH" -H 'Content-Type: application/json' -X POST "$REPORT/templates" -d @-
# 更新：version 取自 GET /templates/{name}，模板在此之后被改过时返回 409；省略则直接覆盖
jq -n --rawfile s template.yaml --arg v "$VERSION" '{source: $s, version: $v}' |
  curl -sH "$AUTH" -H 'Content-Type: application/json' -X PUT "$REPORT/templates/node-load" -d @-
# 删除，返回 204
curl -sH "$AUTH" -X DELETE "$REPORT/templates/node-load"
# 设为平台默认模板，返回 204；指定 {"scope": "builtin", "name": "generic"} 时用内置模板
curl -sH "$AUTH" -H 'Content-Type: application/json' -X PUT "$REPORT/default-template" -d '{"scope": "platform", "name": "node-load"}'
# 取消平台默认模板，返回 204，报告回退到 generic
curl -sH "$AUTH" -X DELETE "$REPORT/default-template"
```

- 返回 201、200、204 时，报告服务的模板表已包含本次写入，随后的报告请求可直接使用；若期间有人做了更晚的修改，以更晚的为准。
- 报告服务的 watch 5 秒内未同步到本次写入（如正在重连）时返回 202：写入已保存，同步后生效，在此之前报告请求可能仍使用旧模板，新建的模板可能返回 404。新建、更新的 202 响应体仍是保存的模板内容。
- 经 Nexus 调用时，新建与更新以 `X-Remote-User` 记录创建者与最后修改者（对象注解 `inspection-report.nexus.kubesphere.io/created-by`、`updated-by`），模板列表与详情返回 `createdBy`、`updatedBy`；没有该请求头的更新会清除修改者，而不是保留上一位的。
- 内置模板不可更新或删除，新建时也不能使用内置模板名，均返回 409；名称已被占用时同样返回 409。
- 报告服务以 `templates.dir` 读取模板或关闭 watch 时没有可写的存储，写接口返回 409。
- 删除不检查巡检任务是否引用该模板；之后指定该模板的报告请求返回 404。删除的若是默认模板，指针保留，报告回退到 `generic`，直到重新设置默认模板或同名模板再次创建。
- 设置默认模板只改写指针，不改动任何模板。指定的模板须已在模板列表中且能渲染（`ready` 或 `stale`），否则返回 404。返回 204 时随后未指定模板的报告请求即使用新的默认模板，watch 未及时同步时返回 202。`GET /templates` 的 `defaultTemplate` 是指针本身（含设置者 `updatedBy`），条目的 `default` 标出实际生效的模板，两者不同说明指针指向的模板已删除或无法加载。

### 租户模板

集群巡检的报告服务打开了租户路由：同一组接口挂在 `$REPORT/tenants/<租户>/services/cluster-inspection` 下（`$REPORT` 为集群巡检的 `/kapis/cluster-inspection-report.nexus.kubesphere.io/v1alpha1`），由 Nexus 按成员在该租户的角色鉴权。被授予 `cluster-inspection-viewer` 的成员可以用租户或平台的模板查看、导出报告，`cluster-inspection-admin` 还可以写租户模板与默认模板，两个角色都没有的成员无权访问；平台模板对租户只读；平台管理员可以访问平台路由与所有租户路由。

- 租户模板存为 `ReportTemplate/tenant.<租户>.<模板名>`，只对本租户可见，随租户删除；模板名只在本租户内唯一，可以与平台模板同名。每个租户最多 50 个（`tenant_templates.max_per_tenant`），超出时新建返回 409。
- 租户路由的 `GET /templates` 列出内置、平台与本租户模板，条目的 `scope` 区分三者；`GET`、`PUT`、`DELETE /templates/{name}` 与 `POST /templates` 只作用于本租户模板。平台模板对租户只读，以 `GET /platform-templates/{name}` 读取后可复制为租户模板。
- 报告请求以 `{"scope": "tenant", "name": ...}` 指定本租户模板，以 `platform`、`builtin` 指定平台与内置模板。租户路由只接受本租户的记录（巡检任务标签 `inspection.nexus.kubesphere.io/tenant` 等于路径中的租户），否则返回 403。
- 租户默认模板由指针 `ReportTemplateDefault/tenant.<租户>` 指定，可指向本租户、平台或内置模板。报告依次使用租户默认模板、平台默认模板与 `generic`；`DELETE /default-template` 取消租户默认模板，回到平台默认模板。

```bash
TENANT=$REPORT/tenants/<租户>/services/cluster-inspection
# 复制平台模板 customized 为租户模板 my-report
curl -sH "$AUTH" "$TENANT/platform-templates/customized" |
  jq '{name: "my-report", source: .source}' |
  curl -sH "$AUTH" -H 'Content-Type: application/json' -X POST "$TENANT/templates" -d @-
# 设为租户默认模板
curl -sH "$AUTH" -H 'Content-Type: application/json' -X PUT "$TENANT/default-template" -d '{"scope": "tenant", "name": "my-report"}'
```

## 调试

报告服务不读取巡检数据，调试时先从 Nexus 巡检 API 取出一条记录的原始数据，再提交给报告服务。`$NEXUS` 为 Nexus 地址，`$TOKEN` 为可读取该记录的用户 token：

```bash
INSPECTION=$NEXUS/kapis/inspection.nexus.kubesphere.io/v1alpha1/services/inspection
# 集群巡检为 cluster-inspection-report.nexus.kubesphere.io，租户路由再加 /tenants/<租户>/services/cluster-inspection
REPORT=$NEXUS/kapis/platform-inspection-report.nexus.kubesphere.io/v1alpha1
AUTH="Authorization: Bearer $TOKEN"
curl -sH "$AUTH" "$INSPECTION/tasks/<record>?scope=platform" > task.json
curl -sH "$AUTH" "$INSPECTION/plans/<plan>?scope=platform" > plan.json
curl -sH "$AUTH" "$INSPECTION/tasks/<record>/report?scope=platform&type=json" > results.json
jq -n --slurpfile t task.json --slurpfile p plan.json --slurpfile r results.json \
  '{task: $t[0], plan: $p[0], results: $r[0].items, scope: "platform", lang: "zh"}' > record.json
```

查看数据上下文，对照字段编写表达式：

```bash
curl -sH "$AUTH" -H 'Content-Type: application/json' -X POST "$REPORT/contexts" -d @record.json
```

在部署前用预览接口试算，模板不合法时返回每个问题的位置：

```bash
jq --rawfile s template.yaml '. + {source: $s}' record.json |
  curl -sH "$AUTH" -H 'Content-Type: application/json' -X POST "$REPORT/previews" -d @-
```

## 文本与表达式

模板字段分两类：

- 文本字段（标题、列名、单元格值等）使用 [MiniJinja](https://docs.rs/minijinja) 模板语法：`"{{ cluster.name }} 集群"`，也可以用 `{% if %}`、`{% set %}`。
- 表达式字段（`when`、`forEach`、`rows`、`alert`、`vars`、写成字符串的 `level`）是一个 MiniJinja 表达式，可以带或不带 `{{ }}`，保留结果的类型（列表、布尔、数值）。

读取不存在的字段得到空值，不会报错；数字按 JavaScript 的写法输出（`37` 而不是 `37.0`）。

## 顶层字段

| 字段              | 说明                                                     |
| ----------------- | -------------------------------------------------------- |
| `schemaVersion`   | 固定为 `1`                                               |
| `displayName`     | 各语言的模板名称，用于选择模板                           |
| `description`     | 各语言的说明                                             |
| `defaultLanguage` | 缺少当前语言的文案时使用的语言                           |
| `messages`        | 各语言的文案，`t('key', name=value)` 读取并替换 `{name}` |
| `vars`            | 名称到表达式，渲染前求值一次，所有积木可用               |
| `title`           | 报告标题，也是导出 PDF 的默认名称                        |
| `subtitles`       | 标题下的文本行，空行省略                                 |
| `pdf`             | PDF 版式参数，见下文                                     |
| `blocks`          | 积木列表                                                 |

`t('key', default='…')` 在文案不存在时返回 `default`；不带 `default` 时返回 key 本身。语言回退顺序：请求的语言、其基础语言（`zh-CN` → `zh`）、`defaultLanguage`。

## 积木

所有积木支持 `when`（为假时不渲染）和 `pdfOnly`（只出现在 PDF 中）。`level` 为 1 或 2，也可以是表达式，如 `"2 if scope == 'cluster' else 1"`。

| 积木           | 字段                                                                                                       |
| -------------- | ---------------------------------------------------------------------------------------------------------- |
| `section`      | `forEach`、`vars`、`title`、`level`、`cluster`、`blocks`                                                   |
| `heading`      | `level`、`text`                                                                                            |
| `table`        | `title`、`level`、`forEach`、`rows`、`as`（行变量名，默认 `row`）、`vars`、`columns`、`limit`、`emptyText` |
| `lines`        | `lines`：每行有 `forEach`、`vars`、`when`、`parts`（`text` 与 `alert`）                                    |
| `descriptions` | `items`：每项有 `when`、`label`、`value`、`alert`                                                          |

- `forEach: name in expression` 对每一项重复：`section` 每项生成一个分组，`table` 把各项的行依次合并成一张表，`lines` 每项一行。`section` 的某一项出错时只有该项显示为错误积木，其余分组照常。
- `vars` 在每一项的作用域中求值（`section` 在 `when` 之前，`table` 在每一行的列之前）。
- 表格的列有 `title`、`value` 和可选的 `alert`（为真时单元格标为异常）。行变量之外还有 `rowIndex`。
- 表格的 `limit` 是整张表的行数上限：达到后不再读取其余的行，因此 `rows` 超过行数上限时，只要 `limit` 不超过上限就不会出错。
- `section` 的 `cluster` 标明分组对应的集群，控制台据此提供集群选择。

## 数据上下文

| 名称       | 说明                                                                                                                    |
| ---------- | ----------------------------------------------------------------------------------------------------------------------- |
| `lang`     | 报告语言                                                                                                                |
| `timezone` | 请求的时区，如 `+08:00`                                                                                                 |
| `scope`    | `platform` 或 `cluster`                                                                                                 |
| `task`     | 巡检记录：`name`、`plan`、`phase`、`startTime`、`endTime`                                                               |
| `plan`     | 巡检任务：`name`、`ruleGroups`                                                                                          |
| `clusters` | 每个集群一项，见下文                                                                                                    |
| `findings` | 所有集群、所有结果类型的问题：`cluster`、`type`、`name`、`level`、`message`、`node`、`namespace`、`resource`、`details` |

集群的字段：`name`、`provider`、`error`（结果读取失败时有值，其余字段为空）、`ruleTotal`（各规则类型的巡检项数）、`prometheus`（按规则名索引，每条规则有 `rule`、`level`、`assert`、`rawDataEnabled`、`samples`），以及保留 KubeEye 原始字段的 `opa`、`nodeInfo`、`fileChange`、`fileFilter`、`sysctl`、`systemd`、`command`、`component`、`serviceConnect`、`status`（没有该类型结果时为空）。

Prometheus 样本：`labels`、`value`（数值，无法解析时为空）、`rawValue`（原文）、`metricName`、`timestamp`、`raw`（KubeEye 保存的整段字符串）。

`findings` 的 `type` 与 `ruleTotal` 的键一致：`opa`、`promQL`、`filechange`、`filefilter`、`sysctl`、`systemd`、`customcommand`、`nodeinfo`、`serviceconnect`、`component`。`details` 放各类型特有的字段，如 `path`、`reason`、`rule`、`command`、`mount`、`resourcesType`、`endpoint`。

## 函数

| 函数                                | 说明                                             |
| ----------------------------------- | ------------------------------------------------ |
| `samples(cluster, 'rule')`          | 规则的样本列表，没有时为空列表                   |
| `metric(cluster, 'rule', default)`  | 规则最后一个样本的值，没有时为 `default`         |
| `top(cluster, 'rule')`              | 值最大的样本，并列取第一个                       |
| `top_across(clusters, 'rule')`      | 各集群中值最大的样本：`{cluster, sample}`        |
| `rules(cluster)`                    | 集群的 Prometheus 规则列表，按名称排序           |
| `has_metric(cluster, 'a', ['b'])`   | 任一规则有样本                                   |
| `sample_count(cluster, 'a', ['b'])` | 规则的样本总数                                   |
| `ratio(a, b)`                       | `a / b`；`b` 为 0 或缺失时为 0，两者都缺失时为空 |
| `product(list1, list2)`             | 两个列表的所有组合 `[a, b]`                      |
| `range`、`dict` 等                  | MiniJinja 内置函数                               |

## 过滤器

| 过滤器                                | 示例                                     | 结果               |
| ------------------------------------- | ---------------------------------------- | ------------------ |
| `percent(digits=2)`                   | `0.5321 \| percent`                      | `53.21%`           |
| `fixed(digits=2, scale=1, suffix='')` | `0.0123 \| fixed(2, 1000)`               | `12.30`            |
| `quantity(resource)`                  | `8193200128 \| quantity('memory')`       | `7.631 Gi`         |
| `bytes`                               | `1536 \| bytes`                          | `1.5 KiB`          |
| `dash`                                | `none \| dash`                           | `-`                |
| `num`                                 | `'0.5' \| num`                           | `0.5`              |
| `avg(attribute)`                      | `samples \| avg('value')`                | 平均值             |
| `datetime(format, tz=...)`            | `task.startTime \| datetime('%Y-%m-%d')` | 按 `timezone` 换算 |
| `duration`                            | `3723 \| duration`                       | `1h 2m 3s`         |

`percent`、`fixed`、`quantity` 对缺失值输出 `-`，对非数字文本原样输出。`digits` 为 0 到 100；`datetime` 使用 [chrono 的格式](https://docs.rs/chrono/latest/chrono/format/strftime/index.html)。参数不合法时积木显示为错误积木。MiniJinja 自带的 `sort`、`selectattr`、`rejectattr`、`map`、`groupby`、`sum`、`max`、`min`、`length`、`join`、`default` 等均可使用。

## PDF

`pdf` 的字段：`paper`（Typst 纸张名，默认 `a4`）、`primaryColor`（`#rrggbb`，用于标题）、`organization`、`header`、`footer`（文本字段）、`logo`（base64 的 PNG、JPEG 或 SVG data URI，默认上限 512 KiB）、`cover`（封面）、`toc`（目录）、`font`（字体族名，如 `Noto Sans CJK SC`）。`paper` 必须是 Typst 支持的纸张名（不区分大小写），`logo` 必须能按声明的格式解码，否则模板无法保存：PNG 与 JPEG 的宽高不超过 4096 像素。SVG 必须是未压缩的文本，引用的外部文件不会读取；内嵌的 PNG、JPEG、GIF、WebP 同样要能解码且宽高不超过 4096 像素，不能内嵌压缩的 SVG。导出时带滤镜的分组会栅格化：logo 在封面上高 36pt（页眉中 18pt），滤镜区域按显示大小的 4 倍栅格化，每边最多 5000 像素；内嵌图片的像素与滤镜栅格化的像素合计不超过 4096 × 4096。滤镜区域远大于 logo 本身时（例如 `filterUnits="userSpaceOnUse"` 设了很大的范围）容易超出上限。`font` 只能使用镜像中已有的字体，排在内置字体之前，缺字时由内置字体补足。

## 限制

每次渲染默认限时 5 秒，每个表达式有执行预算，整份报告最多 2000 个积木（分组本身也计数），每张表与每个 `forEach` 最多 5000 项，`product` 的结果同样最多 5000 对，模板不超过 1 MiB。超出限制或求值出错的积木显示为错误积木（错误积木同样计入积木数），其余照常渲染；超时时其余内容省略，`notices` 中有 `renderTimeout`。
