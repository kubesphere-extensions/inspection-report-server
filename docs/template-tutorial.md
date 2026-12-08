# 巡检报告模板配置教程

> 面向交付工程师与平台管理员：从零编写、调试、定制 PDF 并部署 KubeSphere Nexus 巡检报告模板的完整实践教程。
>
> - 快速字段速查见[报告模板编写指南](./templates.md)
> - 整体架构与设计取舍见[巡检报告服务设计](./design.md)
> - 完整字段契约见 [`schemas/report-template.schema.json`](../schemas/report-template.schema.json) 与 [`schemas/data-context.schema.json`](../schemas/data-context.schema.json)

---

## 目录

1. [核心概念与工作流](#1-核心概念与工作流)
2. [快速上手：从零编写第一个模板](#2-快速上手从零编写第一个模板)
3. [理解数据上下文（DataContext）](#3-理解数据上下文datacontext)
4. [积木系统与常用编写配方](#4-积木系统与常用编写配方)
5. [内置函数与过滤器速查](#5-内置函数与过滤器速查)
6. [定制 PDF 版式与品牌样式](#6-定制-pdf-版式与品牌样式)
7. [本地开发与在线调试](#7-本地开发与在线调试)
8. [部署与运维管理（三种方式）](#8-部署与运维管理三种方式)
9. [运行限制与常见问题排查](#9-运行限制与常见问题排查)

---

## 1. 核心概念与工作流

### 1.1 模板是什么

巡检报告模板是一份 **YAML 文件**，使用 [MiniJinja](https://docs.rs/minijinja) 模板与表达式语法描述：

- **报告由哪些积木组成**（分组 `section`、标题 `heading`、表格 `table`、摘要行 `lines`、键值摘要 `descriptions`）。
- **每个积木从数据上下文中读取什么数据**，以及如何过滤、排序、聚合、格式化和异常标红。
- **PDF 导出时的版式参数**（纸张、主色、字体、Logo、封面、目录、页眉页脚）。

报告服务拿到前端提交的巡检记录后，先规范化为统一的数据上下文，再按模板求值生成 `ReportDocument`（供控制台页面渲染）或编译为 PDF。**修改报告内容只需更新模板配置，无需改代码或重新部署服务。**

### 1.2 三类模板的关系

| 类别 | 来源 | 特点与适用场景 |
| --- | --- | --- |
| 内置兜底模板 `generic` | 编译进服务镜像（[`crates/report-template/src/template/builtin/generic.yaml`](../crates/report-template/src/template/builtin/generic.yaml)） | 只读，不可修改或删除，同名的平台模板会被忽略。适用于任何规则组；当未配置默认模板、默认模板已删除或无法加载，或本地无 Kubernetes 运行时作为兜底。 |
| 随部署下发的模板 `customized` | 内容位于 [`deploy/templates/customized.yaml`](../deploy/templates/customized.yaml)，由 `deploy/kustomization.yaml` 填入 `deploy/templates.yaml` 中的 `ReportTemplate/platform.customized` | 不编译进镜像（`builtin: false`），依赖 `cmft` 规则组（集群健康看板）。各环境可在 Kustomize overlay 中删除、替换或补充。 |
| 平台模板 | 报告服务所在命名空间（平台巡检 `service-platform-inspection`，集群巡检 `service-cluster-inspection`）下的 `ReportTemplate` 对象 | 平台巡检与集群巡检各有一份。对象名为 `platform.<模板名>`，内容放在 `spec.source`；模板名为 1 至 63 个小写字母、数字或 `-`。可通过写接口、`kubectl`/Helm 或 Kustomize overlay 管理，变更秒级生效。 |

集群巡检另有租户模板（`ReportTemplate/tenant.<租户>.<模板名>`），只对本租户可见，经租户路由维护，见[模板编写指南](./templates.md#租户模板)。

### 1.3 默认模板规则

报告请求未指定 `template` 字段时，报告服务按默认模板指针 `ReportTemplateDefault/platform` 选择模板（集群巡检的租户路由先看租户指针 `tenant.<租户>`，没有或指向的模板不可用时再看平台指针）：

1. 指针指向的模板存在且**可渲染**（状态为 `ready` 或保留了上一可用版本的 `stale`）时使用它。指针由 `PUT /default-template` 设置，`spec.template` 为 `{scope: platform, name: <模板名>}` 或 `{scope: builtin, name: generic}`。
2. 没有指针，或指向的模板已删除、从未加载成功（`failed`）时，回退使用内置 `generic`。指针不会因模板删除而改变：同名模板再次创建后重新生效。
3. `GET /templates` 的 `defaultTemplate` 是指针本身，条目的 `default` 标出实际生效的模板。

### 1.4 推荐开发流

```
编写 template.yaml（可复制 generic.yaml 或 customized.yaml 起步）
   │
   ▼
获取一条真实巡检记录 record.json ──▶ POST /contexts 查看数据结构
   │
   ▼
POST /previews 试算模板 ──▶ 检查校验问题（issues）与错误积木
   │
   ▼
发布到集群（写接口 / ReportTemplate 对象 / Kustomize overlay）
   │
   ▼
POST /reports & POST /reports/export 验证页面文档与 PDF 效果
```

---

## 2. 快速上手：从零编写第一个模板

### 2.1 最小可运行模板

一份合法的模板至少需要 4 个顶层字段：`schemaVersion`、`defaultLanguage`、`title` 和 `blocks`。

```yaml
schemaVersion: 1
defaultLanguage: zh
title: 巡检简报
blocks:
  - kind: table
    title: 集群列表
    rows: clusters
    columns:
      - title: 集群名称
        value: "{{ row.name }}"
      - title: 状态
        value: "{{ '读取失败' if row.error else '正常' }}"
        alert: "row.error"
```

字段说明：
- `schemaVersion`: 固定为 `1`。
- `defaultLanguage`: 当请求语言缺少文案时的回退语言（如 `zh`）。
- `title`: 报告标题（支持模板语法），同时作为导出 PDF 时的默认标题。
- `blocks`: 积木列表，按顺序渲染。这里用一张 `table` 遍历 `clusters`，`row` 是默认的行变量名，`alert` 为真时单元格会标红。

### 2.2 进阶实战：编写一份完整的节点负载与异常巡检模板

下面我们把最小模板扩充为一份生产可用的模板，涵盖 **多语言、变量 `vars`、副标题、键值摘要 `descriptions`、摘要行 `lines`、按集群分组 `section`、Top N 排序表格、PDF 封面与目录**。完整示例也可参考 [`examples/templates/node-load.yaml`](../examples/templates/node-load.yaml)。

```yaml
schemaVersion: 1
displayName:
  zh: 节点负载与异常巡检报告
  en: Node Load & Issues Report
description:
  zh: 汇总各集群巡检概况、节点 15 分钟平均负载 Top 10 以及异常项。
  en: Summarizes cluster overview, top 10 nodes by 15-minute load, and findings.
defaultLanguage: zh

# 多语言文案，在模板中通过 t('key', param=value) 读取
messages:
  zh:
    title: 节点负载与异常巡检报告
    inspectionDate: "巡检日期：{date}"
    clusterCount: "共巡检 {count} 个集群"
    summary: 巡检摘要
    planName: 巡检任务
    phase: 执行状态
    totalClusters: 集群总数
    failedClusters: 异常读取集群
    totalFindings: 发现问题总数
    clusterSection: "{cluster} 集群"
    loadTable: "{cluster} 集群 15 分钟负载（Top 10）"
    node: 节点
    load15: 15 分钟平均负载
    noLoadData: 暂无节点负载指标
    issuesTable: 异常问题明细
    issueType: 规则类型
    issueName: 规则/资源名
    issueLevel: 级别
    issueMsg: 详情
    noData: 暂无异常数据
    statusLine: "集群 {cluster}："
    normal: 正常
    abnormal: "存在 {count} 项异常"
  en:
    title: Node Load & Issues Report
    inspectionDate: "Inspection Date: {date}"
    clusterCount: "{count} clusters inspected"
    summary: Summary
    planName: Inspection Plan
    phase: Phase
    totalClusters: Total Clusters
    failedClusters: Failed Clusters
    totalFindings: Total Findings
    clusterSection: "{cluster} Cluster"
    loadTable: "{cluster} Top 10 Node 15-minute Load"
    node: Node
    load15: 15m Load Average
    noLoadData: No node load metrics
    issuesTable: Issue Details
    issueType: Type
    issueName: Name
    issueLevel: Level
    issueMsg: Message
    noData: No abnormal data
    statusLine: "Cluster {cluster}: "
    normal: Normal
    abnormal: "{count} issue(s)"

# 顶层 vars：渲染前求值一次，所有积木均可直接使用
vars:
  healthy: "clusters | rejectattr('error') | list"
  failed: "clusters | selectattr('error') | list"

title: "{{ t('title') }}"
subtitles:
  - "{% if task.startTime %}{{ t('inspectionDate', date=(task.startTime | datetime('%Y-%m-%d'))) }}{% endif %}"
  - "{{ t('clusterCount', count=(clusters | length)) }}"

pdf:
  paper: a4
  primaryColor: "#1a73e8"
  organization: KubeSphere
  header: "{{ t('title') }}"
  footer: "{{ task.name }}"
  cover: true
  toc: true

blocks:
  # 1. 键值摘要（仅展示关键元信息）
  - kind: heading
    level: 1
    text: "{{ t('summary') }}"

  - kind: descriptions
    items:
      - label: "{{ t('planName') }}"
        value: "{{ plan.name | dash }}"
      - label: "{{ t('phase') }}"
        value: "{{ task.phase | dash }}"
        alert: "task.phase == 'Failed'"
      - label: "{{ t('totalClusters') }}"
        value: "{{ clusters | length }}"
      - label: "{{ t('failedClusters') }}"
        when: "failed | length > 0"
        value: "{{ failed | map(attribute='name') | join(', ') }}"
        alert: "true"
      - label: "{{ t('totalFindings') }}"
        value: "{{ findings | length }}"
        alert: "findings | length > 0"

  # 2. 摘要文本行（按健康集群逐行输出状态，异常数量标红）
  - kind: lines
    lines:
      - forEach: c in healthy
        vars:
          cnt: "findings | selectattr('cluster', 'equalto', c.name) | list | length"
        parts:
          - text: "{{ t('statusLine', cluster=c.name) }}"
          - text: "{{ t('abnormal', count=cnt) if cnt > 0 else t('normal') }}"
            alert: "cnt > 0"

  # 3. 按集群分组（带 cluster 字段，控制台可据此提供集群切换）
  - kind: section
    forEach: cluster in healthy
    title: "{{ t('clusterSection', cluster=cluster.name) }}"
    cluster: "{{ cluster.name }}"
    level: 1
    vars:
      clusterFindings: "findings | selectattr('cluster', 'equalto', cluster.name) | list"
    blocks:
      - kind: table
        level: 2
        title: "{{ t('loadTable', cluster=cluster.name) }}"
        rows: "samples(cluster, 'node_load_15') | sort(attribute='value', reverse=true)"
        limit: 10
        emptyText: "{{ t('noLoadData') }}"
        columns:
          - title: "{{ t('node') }}"
            value: "{{ row.labels.node | default(row.labels.instance) | dash }}"
          - title: "{{ t('load15') }}"
            value: "{{ row.value | fixed }}"
            alert: "row.value is not none and row.value > 10"

      - kind: table
        level: 2
        when: "clusterFindings | length > 0"
        title: "{{ t('issuesTable') }} ({{ clusterFindings | length }})"
        rows: clusterFindings
        columns:
          - title: "{{ t('issueType') }}"
            value: "{{ row.type }}"
          - title: "{{ t('issueName') }}"
            value: "{{ row.name | dash }}"
          - title: "{{ t('issueLevel') }}"
            value: "{{ row.level | dash }}"
            alert: "row.level in ['danger', 'critical', 'error']"
          - title: "{{ t('issueMsg') }}"
            value: "{{ row.message | dash }}"
```

> **提示**：上述模板中 `messages.zh.noData` / `messages.en.noData` 具有特殊作用——当表格没有显式配置 `emptyText` 且行数为 0 时，引擎会自动使用 `messages` 中的 `noData` 文案（若未定义则默认中文显示 `暂无数据`、其他语言显示 `No data`）。

---

## 3. 理解数据上下文（DataContext）

模板能读取的所有变量都来自规范化后的 `DataContext`（JSON Schema 见 [`schemas/data-context.schema.json`](../schemas/data-context.schema.json)）。在编写复杂表达式前，强烈建议先用 `POST /contexts` 查看一条真实记录的输出。

### 3.1 顶层字段

| 变量名 | 类型 | 说明 |
| --- | --- | --- |
| `schemaVersion` | 整数 | 数据上下文契约版本，当前为 `1` |
| `lang` | 字符串 | 本次渲染的语言，如 `zh`、`en`（请求未传时默认 `zh`） |
| `timezone` | 字符串 | 本次渲染的时区偏移，如 `+08:00`、`UTC`（请求未传时默认 `+00:00`），`datetime` 过滤器默认使用此值 |
| `scope` | 字符串 | 巡检范围：`platform`（平台巡检）或 `cluster`（集群巡检） |
| `task` | 对象 | 巡检记录信息：`name`、`plan`、`phase`（`Pending`/`Running`/`Succeeded`/`Failed`）、`startTime`（RFC 3339）、`endTime`（RFC 3339） |
| `plan` | 对象 | 巡检任务信息：`name`、`ruleGroups`（规则组名称列表） |
| `clusters` | 列表 | 每个集群一条记录，结构见下文 3.2 |
| `findings` | 列表 | 所有集群、所有规则类型中判定为异常的问题汇总，结构见下文 3.3 |

### 3.2 `clusters[]` 集群对象结构

```json
{
  "name": "host",
  "provider": "kubesphere",
  "error": null,
  "ruleTotal": {
    "opa": 12,
    "promQL": 25,
    "sysctl": 4
  },
  "prometheus": {
    "node_load_15": {
      "name": "node_load_15",
      "rule": "node_load15 > 10",
      "level": "warning",
      "assert": true,
      "rawDataEnabled": true,
      "samples": [
        {
          "labels": { "node": "worker-1", "instance": "10.0.0.1:9100" },
          "value": 12.5,
          "rawValue": "12.5",
          "metricName": "node_load15",
          "timestamp": "1733011200",
          "assert": true,
          "raw": "{\"metricName\"=\"node_load15\", \"node\"=\"worker-1\", \"timestamp\"=\"1733011200\", \"value\"=\"12.5\"}"
        }
      ]
    }
  },
  "opa": { "...KubeEye opaResult 原始结构..." },
  "nodeInfo": [ "...KubeEye nodeInfo 原始列表..." ],
  "fileChange": [ "..." ],
  "fileFilter": [ "..." ],
  "sysctl": [ "..." ],
  "systemd": [ "..." ],
  "command": [ "..." ],
  "component": [ "..." ],
  "serviceConnect": [ "..." ],
  "status": { "...KubeEye InspectResult.status 原始结构..." }
}
```

关键说明：
- **`error`**：当该集群的巡检结果读取失败或未上报结果时有值，且其余数据字段均为空。模板通常先过滤出健康集群：`clusters | rejectattr('error') | list`。
- **`prometheus`**：按规则名索引的字典。每个样本的 `labels` 已经解析为键值对（去除了 `value`、`timestamp`、`metricName`），`value` 已转为浮点数（无法解析为有限数值时为 `null`，原文保存在 `rawValue`）。
- **原始结果字段**：`opa`、`nodeInfo`、`fileChange`、`fileFilter`、`sysctl`、`systemd`、`command`、`component`、`serviceConnect`、`status` 保留 KubeEye 原始字段；没有对应类型结果时为 `null`。

### 3.3 `findings[]` 异常问题汇总

`findings` 将所有集群的异常项统一拍平，便于编写通用明细表或按集群/类型统计数量：

| 字段 | 说明 |
| --- | --- |
| `cluster` | 所属集群名 |
| `type` | 规则类型，与 `ruleTotal` 的键一致：`opa`、`promQL`、`filechange`、`filefilter`、`sysctl`、`systemd`、`customcommand`、`nodeinfo`、`serviceconnect`、`component` |
| `name` | 规则名或资源名（`opa` 为资源名） |
| `level` | 风险级别 |
| `message` | 问题描述或异常值 |
| `node` | 节点名（如有；`promQL` 依次取样本的 `node` 或 `instance` 标签） |
| `namespace` | 命名空间（如有） |
| `resource` | Kubernetes 资源类型（仅 `opa` 有值，如 `Deployment`） |
| `details` | 各类型特有的扩展字段字典（见下表） |

各 `type` 在 `details` 中的特有字段：

| `type` | `details` 字段 |
| --- | --- |
| `opa` | `reason` |
| `promQL` | `rule`（PromQL 语句） |
| `filechange` / `filefilter` | `path` |
| `customcommand` | `command` |
| `nodeinfo` | `resourcesType`、`mount` |
| `serviceconnect` | `endpoint` |

---

## 4. 积木系统与常用编写配方

### 4.1 文本字段 vs 表达式字段

模板中的字段严格分为两类，理解两者的区别能避免大多数语法错误：

- **文本字段**（`title`、`subtitles[]`、`heading.text`、`table.title`、`table.emptyText`、`columns[].title`、`columns[].value`、`parts[].text`、`descriptions.items[].label`、`descriptions.items[].value`、`section.title`、`section.cluster`、`pdf.organization`、`pdf.header`、`pdf.footer`）：
  - 按 MiniJinja **文本模板**渲染，始终输出字符串。
  - 可写纯文本，也可用 `{{ ... }}` 插值，或使用 `{% if %}...{% endif %}`、`{% set %}` 等控制语句。
  - 例如：`"{% if scope == 'cluster' %}{{ cluster.name }} 集群{% endif %}"`。
- **表达式字段**（`when`、`forEach` 的右侧、`rows`、`alert`、`vars` 的值、写成字符串的 `level`）：
  - 按单个 MiniJinja **表达式**求值，**保留结果的原始类型**（列表、布尔、数字、对象）。
  - 可以不写 `{{ }}`（推荐，更简洁），写成 `"{{ expr }}"` 同样兼容。
  - 例如：`rows: "samples(cluster, 'node_load_15')"`、`alert: "row.value > 0.8"`、`level: "2 if scope == 'cluster' else 1"`。

> **容错与数字格式**：
> - 访问不存在的属性不会报错，而是得到空值（Chainable Undefined），方便安全链式访问如 `top(c, 'cpu').labels.node`。
> - 数字按 JavaScript 习惯输出（例如 `37` 而不是 `37.0`），与控制台历史输出保持一致。

### 4.2 顶层字段完整清单

| 字段 | 必填 | 默认值 | 说明 |
| --- | --- | --- | --- |
| `schemaVersion` | 是 | - | 必须为 `1` |
| `defaultLanguage` | 是 | - | 不可为空，如 `zh`、`en` |
| `title` | 是 | - | 报告标题（文本字段）；若求值为空或出错，回退到 `displayName` 或 `Inspection Report` |
| `blocks` | 是 | - | 积木列表 |
| `displayName` | 否 | `{}` | 各语言的模板展示名，如 `{ zh: ..., en: ... }` |
| `description` | 否 | `{}` | 各语言的模板说明 |
| `messages` | 否 | `{}` | 各语言的文案字典，`t('key', ...)` 读取 |
| `vars` | 否 | `{}` | 顶层变量（名称 → 表达式），渲染前求值一次，所有积木可用 |
| `subtitles` | 否 | `[]` | 标题下的文本行列表，渲染后为空白的行会自动省略 |
| `pdf` | 否 | 见第 6 节 | PDF 导出参数 |

### 4.3 五种积木详解

所有积木都支持两个通用字段：
- `when`（表达式，可选）：求值为假时跳过该积木，不渲染。
- `pdfOnly`（布尔，默认 `false`）：为 `true` 时仅在 PDF 导出时显示，控制台页面不显示（常用于给 PDF 目录补充一级章节标题）。

#### 1) `section`（分组）

用于组织子积木，支持按列表循环重复整个章节：

```yaml
- kind: section
  forEach: cluster in healthy
  when: "cluster.component is not none"
  title: "{{ cluster.name }} 集群"
  cluster: "{{ cluster.name }}"   # 标明所属集群，供控制台提供集群筛选
  level: 1                        # 1 或 2，也可写表达式
  vars:
    found: "findings | selectattr('cluster', 'equalto', cluster.name) | list"
  blocks:
    - kind: table
      ...
```

- **求值顺序**：先展开 `forEach` → 在每一项作用域内计算 `vars` → 再判断 `when` → 再渲染 `title`、`cluster`、`level` 与子 `blocks`。
- **错误隔离**：`forEach` 的某一项出错时，仅该项显示为错误积木，其余分组照常渲染。

#### 2) `heading`（标题）

独立的一级或二级标题：

```yaml
- kind: heading
  level: 1        # 支持 1、2 或返回 1/2 的表达式
  text: "{{ t('overview') }}"
  pdfOnly: true   # 仅在 PDF 中作为章节标题（会进入目录）
```

#### 3) `table`（表格）

最常用的数据展示积木：

```yaml
- kind: table
  level: 2
  title: "{{ t('filesystemAvailable') }}"
  forEach: c in healthy                     # 可选：将多个集群的行合并进同一张表
  rows: "samples(c, 'filesystem_avail')"    # 必填：返回列表的表达式
  as: sample                                # 可选：行变量名，默认 row
  vars:
    isLow: "sample.value is not none and sample.value < 0.2"
  limit: 100                                # 可选：仅保留前 N 行
  emptyText: "{{ t('noData') }}"            # 可选：0 行时的提示文本
  columns:
    - title: "{{ t('cluster') }}"
      value: "{{ c.name }}"
    - title: "{{ t('node') }}"
      value: "{{ sample.labels.instance }}"
    - title: "{{ t('availablePercent') }}"
      value: "{{ sample.value | percent }}"
      alert: "isLow"
```

- **内置行序号**：在列的 `value`/`alert` 和表级 `vars` 中，除了行变量（默认 `row`），还可以使用从 `0` 开始的 `rowIndex`（例如序号列写 `"{{ rowIndex + 1 }}"`）。
- **`limit` 的性能保护**：达到 `limit` 后立即停止读取后续行。当上游 `rows` 超过默认的 5000 行上限时，只要设置 `limit <= 5000` 就不会触发超限错误。
- **表级 `vars`**：在每一行的列求值之前计算，可引用行变量与 `rowIndex`。

#### 4) `lines`（摘要文本行）

适合在报告开头展示带局部标红的状态摘要：

```yaml
- kind: lines
  lines:
    - forEach: c in healthy
      vars:
        bad: "sample_count(c, abnormalRules) > 0"
      when: "c.name != 'ignored'"
      parts:
        - text: "集群 {{ c.name }}: "
        - text: "{{ '异常' if bad else '正常' }}"
          alert: "bad"
```

每一行由多个 `parts` 拼接而成，单个 `part` 可独立设置 `alert` 实现局部标红。

#### 5) `descriptions`（键值摘要）

以「标签 : 值」形式展示元信息或汇总指标：

```yaml
- kind: descriptions
  items:
    - label: 巡检任务
      value: "{{ plan.name | dash }}"
    - label: 异常总数
      when: "findings | length > 0"
      value: "{{ findings | length }}"
      alert: "true"
```

### 4.4 常用编写配方（Recipes）

#### 配方 1：跨集群 × 多维度合并表格（`forEach` + `product`）

需要将「每个集群 × 每种资源（CPU、内存、Pod）」合并到同一张表时（见 [`deploy/templates/customized.yaml`](../deploy/templates/customized.yaml)）：

```yaml
- kind: table
  level: 2
  title: 资源分配率过高的集群
  forEach: pair in product(healthy, ['cpu', 'memory', 'pod'])
  rows: "samples(pair[0], 'cluster_' ~ pair[1] ~ '_usage_ratio')"
  columns:
    - { title: 集群, value: "{{ pair[0].name }}" }
    - { title: 资源类型, value: "{{ pair[1] | upper }}" }
    - { title: 分配率, value: "{{ row.value | fixed(2, 100, '%') }}" }
```

#### 配方 2：处理缺失指标与除零安全

PromQL 的 `count()` 在结果为 0 时往往不返回样本，结合 `has_metric`、`metric` 的默认值和 `ratio` 可以安全处理：

```yaml
vars:
  hasUsage: "has_metric(c, ['cluster_cpu_usage', 'cluster_cpu_total'])"
  zero: "0 if has_metric(c, 'nodes_total') else none"
```

- 计算使用率：`{{ ratio(metric(c, 'cluster_cpu_usage', 0), metric(c, 'cluster_cpu_total', 0)) | percent if hasUsage else '-' }}`
- 补零展示：`{{ metric(c, 'nodes_not_ready', zero) | dash }}`

#### 配方 3：无样本时的兜底行

例如某集群没有 etcd 备份异常样本时，视为全部节点正常：

```yaml
- kind: table
  forEach: c in healthy
  rows: "samples(c, 'node_loadapp_etcd_backup_status') or [{'fallback': true, 'value': 0}]"
  columns:
    - { title: 集群, value: "{{ c.name }}" }
    - { title: 节点, value: "{{ '全部节点' if row.fallback else row.labels.instance }}" }
    - title: 状态
      value: "{{ '正常' if row.value == 0 else '异常' }}"
      alert: "row.value == 1"
```

#### 配方 4：按 `scope` 动态适配标题层级

集群巡检（`scope == 'cluster'`）包含多个业务集群，集群名占 1 级标题、表格用 2 级标题；平台巡检（`scope == 'platform'`）针对 global 集群，不显示集群分组标题、表格直接升为 1 级标题（见 [`crates/report-template/src/template/builtin/generic.yaml`](../crates/report-template/src/template/builtin/generic.yaml)）：

```yaml
vars:
  multiCluster: "scope == 'cluster'"
blocks:
  - kind: section
    forEach: cluster in clusters
    title: "{% if multiCluster %}{{ cluster.name }} 集群{% endif %}"
    level: 1
    vars:
      tableLevel: "2 if multiCluster else 1"
    blocks:
      - kind: table
        level: "tableLevel"
        ...
```

#### 配方 5：多语言文案与语言回退

`t('key', param=value, default='兜底文案')` 的查找顺序为：

1. 请求的完整语言（如 `zh-CN`）
2. 基础语言（按 `-` 或 `_` 拆分前半部分，如 `zh`）
3. 模板的 `defaultLanguage`
4. 若仍未找到：返回 `default` 参数；未传 `default` 时原样返回 `key`。

---

## 5. 内置函数与过滤器速查

### 5.1 自定义函数

| 函数签名 | 说明 | 示例 |
| --- | --- | --- |
| `t(key, default=..., **kwargs)` | 读取 `messages` 中对应语言的文案，并用命名参数替换 `{name}` | `t('clusterTitle', cluster=c.name)` |
| `samples(cluster, 'rule')` | 返回集群指定 Prometheus 规则的样本列表，不存在时返回 `[]` | `samples(c, 'node_load_15')` |
| `metric(cluster, 'rule', default=none)` | 返回规则最后一个样本的 `value`，无样本或无值时返回 `default` | `metric(c, 'cluster_cpu_total', 0)` |
| `top(cluster, 'rule')` | 返回规则中 `value` 最大的样本（并列取第一个），无样本时返回 `none` | `top(c, 'node_cpu_utilisation').value` |
| `top_across(clusters, 'rule')` | 跨集群找出 `value` 最大的样本，返回 `{cluster, sample}`，无样本时返回 `none` | `top_across(healthy, 'node_cpu_utilisation')` |
| `rules(cluster)` | 返回集群所有 Prometheus 规则列表，按名称字典序排序 | `rules(c) \| selectattr('rawDataEnabled')` |
| `has_metric(cluster, 'a', ...)` | 判断任意一个规则是否有样本（可传多个名称或列表） | `has_metric(c, ['cpu', 'mem'])` |
| `sample_count(cluster, 'a', ...)` | 统计多个规则的样本总数（可传多个名称或列表） | `sample_count(c, abnormalRules)` |
| `ratio(a, b)` | 计算 `a / b`；`b` 为 0 或缺失时返回 `0`，两者均缺失时返回 `none` | `ratio(usage, total) \| percent` |
| `product(list1, list2)` | 计算两个列表的笛卡尔积 `[a, b]`，最多返回 `max_rows`（默认 5000）对 | `product(healthy, ['cpu', 'memory'])` |

MiniJinja 内置函数（如 `range`、`dict`）也可直接使用。

### 5.2 自定义过滤器

| 过滤器 | 参数与默认值 | 示例 | 输出 | 缺失/非数字行为 |
| --- | --- | --- | --- | --- |
| `percent` | `digits=2`（0–100） | `0.53214 \| percent` | `53.21%` | 缺失输出 `-`，非数字原样输出 |
| `fixed` | `digits=2, scale=1, suffix=''` | `0.0123 \| fixed(2, 1000)` / `2.0 \| fixed` | `12.30` / `2`（整数不补零） | 缺失输出 `-`，非数字原样输出 |
| `quantity` | `resource`（`cpu`/`memory`/`disk`/其他） | `3.98765 \| quantity('cpu')` / `8193200128 \| quantity('memory')` | `3.988 Core` / `7.631 Gi` | `0` 输出 `0`，缺失输出 `-`，非数字原样输出 |
| `bytes` | 无 | `1536 \| bytes` | `1.5 KiB` | 缺失输出 `-`，非数字原样输出 |
| `dash` | 无 | `none \| dash` / `'' \| dash` | `-` | `none`/未定义/空字符串输出 `-` |
| `num` | 无 | `'0.5' \| num` | `0.5` | 无法解析时返回 `none` |
| `avg` | `attribute=none`（支持点路径） | `samples \| avg('value')` | 平均值 | 空列表或无有效数字返回 `none` |
| `datetime` | `format='%Y-%m-%d %H:%M:%S', tz=上下文timezone` | `task.startTime \| datetime('%Y-%m-%d', tz='+08:00')` | `2026-12-01` | 接收 RFC 3339 或 Unix 秒；缺失输出 `-`；格式或时区非法会报错 |
| `duration` | 无 | `3723 \| duration` | `1h 2m 3s` | 缺失输出 `-`，非数字原样输出 |

> `datetime` 的格式语法遵循 [chrono strftime](https://docs.rs/chrono/latest/chrono/format/strftime/index.html)；`tz` 支持 `+08:00`、`-05:30`、`UTC`、`Z`。

### 5.3 常用 MiniJinja 内置过滤器

`selectattr`、`rejectattr`、`sort`、`map`、`groupby`、`list`、`length`、`sum`、`max`、`min`、`join`、`default`、`items`、`lower`、`upper`、`first`、`last` 等均可在模板中直接使用。

---

## 6. 定制 PDF 版式与品牌样式

PDF 渲染采用固定版式，模板通过顶层 `pdf` 字段控制视觉参数：

```yaml
pdf:
  paper: a4                        # Typst 纸张名，默认 a4（如 us-letter、a3，不区分大小写）
  primaryColor: "#1a73e8"          # 强调色（#rrggbb），用于标题等元素
  font: "Noto Sans CJK SC"         # 可选：优先使用的字体族名（须为镜像中已安装的字体）
  organization: "KubeSphere 运维团队"  # 封面与页眉中的单位名称（支持模板文本）
  header: "{{ t('title') }}"       # 页眉文字（支持模板文本）
  footer: "内部资料 · {{ task.name }}" # 页脚文字（支持模板文本）
  logo: "data:image/png;base64,iVBORw0KGgo..."
  cover: true                      # 是否生成封面页
  toc: true                        # 是否生成目录页
```

### 6.1 生成 `logo` 的 data URI

`logo` 支持 base64 编码的 PNG、JPEG 或未压缩 SVG：

```bash
# 生成 PNG Logo 的 data URI
printf 'data:image/png;base64,%s\n' "$(base64 < logo.png | tr -d '\n')"

# 生成 SVG Logo 的 data URI
printf 'data:image/svg+xml;base64,%s\n' "$(base64 < logo.svg | tr -d '\n')"
```

校验与安全限制（不合法时模板无法保存或加载）：
- 解码后大小默认不超过 **512 KiB**（由 `render.max_logo_bytes` 控制）。
- PNG / JPEG 必须能按声明格式正常解码，且宽高不超过 **4096 × 4096** 像素。
- SVG 必须是**未压缩文本**（拒绝 `.svgz` / gzip），不读取外部文件引用；若 SVG 内嵌位图（PNG/JPEG/GIF/WebP），单图同样不超过 4096 像素且不可内嵌压缩 SVG。
- 导出时带滤镜的 SVG 分组会按显示大小（封面高 36pt、页眉高 18pt）的 4 倍栅格化，单边上限 5000 像素，内嵌图片与滤镜栅格化的总像素预算不超过 4096 × 4096。避免在 SVG 滤镜上使用超大 `filterUnits="userSpaceOnUse"` 区域。

### 6.2 字体与目录建议

- 镜像默认只内置黑体 `Noto Sans CJK`（Regular 与 Bold，通过 `/usr/share/fonts` 加载），报告全篇使用黑体，不含宋体 `Noto Serif CJK`。指定 `pdf.font` 后会优先使用该字体，缺失字符时自动由内置字体补足；`pdf.font` 设为镜像中没有的字体（如 `Noto Serif CJK SC`）时，整篇报告仍以黑体显示。
- 启用 `toc: true` 时，建议对需要在目录中出现但控制台页面不需要重复显示的大章节，配合 `heading` + `pdfOnly: true` 使用（参见 [`deploy/templates/customized.yaml`](../deploy/templates/customized.yaml)）。

---

## 7. 本地开发与在线调试

### 7.1 准备一条真实的巡检记录 `record.json`

报告服务本身不调用 Nexus 巡检 API，调试时先从 Nexus 取出一条真实巡检记录（`$NEXUS` 为 Nexus 地址，`$TOKEN` 为具备读取权限的 Bearer Token）：

```bash
export NEXUS="https://<nexus-host>"
export TOKEN="<your-token>"

INSPECTION="$NEXUS/kapis/inspection.nexus.kubesphere.io/v1alpha1/services/inspection"
# 集群巡检为 cluster-inspection-report.nexus.kubesphere.io
REPORT="$NEXUS/kapis/platform-inspection-report.nexus.kubesphere.io/v1alpha1"
AUTH="Authorization: Bearer $TOKEN"

# 1. 拉取巡检记录、巡检任务与各集群 type=json 原始结果
curl -sH "$AUTH" "$INSPECTION/tasks/<record-name>?scope=platform" > task.json
curl -sH "$AUTH" "$INSPECTION/plans/<plan-name>?scope=platform" > plan.json
curl -sH "$AUTH" "$INSPECTION/tasks/<record-name>/report?scope=platform&type=json" > results.json

# 2. 拼装成报告服务所需的请求体
jq -n --slurpfile t task.json --slurpfile p plan.json --slurpfile r results.json \
  '{task: $t[0], plan: $p[0], results: $r[0].items, scope: "platform", lang: "zh", tz: "+08:00"}' \
  > record.json
```

> 如果是集群巡检，请求 Nexus 巡检 API 时除将 `scope` 改为 `cluster` 外，还需传入租户和地域参数 `tenant=<tenant>&region=<region>`（如 `?scope=cluster&tenant=<tenant>&region=<region>`），并在 `record.json` 中将 `scope` 设为 `"cluster"`。

### 7.2 方式 A：在本地启动服务调试（无需连接 Kubernetes）

将上面编写的模板保存为 `./my-templates/node-load.yaml`（文件名去掉 `.yaml` 即模板名 `node-load`），使用 `APP_TEMPLATES__DIR` 指向该目录启动（若需本地加载 `customized`，可指向 `./deploy/templates`）：

```bash
cp examples/config.yaml config.yaml
APP_TEMPLATES__DIR=./my-templates cargo run --bin inspection-report-server
```

本地导出 PDF 还需要另开一个终端运行 PDF 渲染服务，并在启动报告模板服务时加上 `APP_PDF__URL=http://127.0.0.1:8081`：

```bash
APP_SERVER__PORT=8081 cargo run --bin report-pdf
```

本地启动后，将 `REPORT` 指向本地地址即可免鉴权调试：

```bash
REPORT="http://127.0.0.1:8080/kapis/platform-inspection-report.nexus.kubesphere.io/v1alpha1"
```

### 7.3 查看上下文、试算预览与导出 PDF

> **在线调试权限说明**：若通过 Nexus 访问线上的报告服务（而非本地 `127.0.0.1:8080`），平台路由只对 `global-admin` 这类拥有全部权限的角色开放；集群巡检的租户路由（`$REPORT/tenants/<租户>/services/cluster-inspection`）对被授予集群巡检角色 `cluster-inspection-viewer`（生成、导出与预览报告）或 `cluster-inspection-admin`（另可写租户模板与默认模板）的租户成员开放，见 README 的[权限](../README.md#权限)。

1. **查看规范化后的数据上下文**（核对字段名、Prometheus 样本标签、findings 结构）：

```bash
curl -sH "$AUTH" -H 'Content-Type: application/json' \
  -X POST "$REPORT/contexts" -d @record.json | jq .
```

2. **用未保存的模板试算预览**（不入库、不影响线上）：

```bash
jq --rawfile s ./my-templates/node-load.yaml '. + {source: $s}' record.json |
  curl -sH "$AUTH" -H 'Content-Type: application/json' \
    -X POST "$REPORT/previews" -d @- | jq .
```

- 模板结构或表达式语法不合法时，返回 **400** 及 `issues` 列表（每项包含精确路径如 `blocks[2].columns[1].alert` 与错误原因）。
- 模板语法合法但运行时某个积木求值出错时，返回 **200**，出错位置渲染为 `kind: "error"` 的错误积木，其余积木照常输出。

3. **验证已保存模板的报告文档与 PDF 导出**：

```bash
# 生成 ReportDocument（template 省略时使用默认模板）
jq '. + {template: {scope: "platform", name: "node-load"}}' record.json |
  curl -sH "$AUTH" -H 'Content-Type: application/json' \
    -X POST "$REPORT/reports" -d @- | jq .

# 导出 PDF（需提供 1–200 字符的 name，且巡检记录已完成且至少有一个健康集群）
jq '. + {template: {scope: "platform", name: "node-load"}, name: "巡检报告-2026-12-03"}' record.json |
  curl -sD headers.txt -H "$AUTH" -H 'Content-Type: application/json' \
    -X POST "$REPORT/reports/export" -d @- -o report.pdf
```

> 如果导出的 PDF 中包含错误积木，响应头会带有 `x-report-has-errors: true`，排查时可检查 `headers.txt`。

---

## 8. 部署与运维管理（三种方式）

### 8.1 方式一：通过模板写接口在线维护（推荐平台管理员）

调用写接口需要 Nexus 授予 `templates` 的 `create`、`update`、`delete` 权限，设置与取消默认模板需要 `default-template` 的 `update`、`deletecollection` 权限（`DELETE /default-template` 路径中没有对象名，Nexus 按 `deletecollection` 鉴权）（平台路由默认仅 `global-admin` 具备；租户路由见[租户模板](./templates.md#租户模板)）。写入前服务端会自动执行与 `/previews` 相同的全量校验，不合法时返回 `400` 且不写入。

> 若上一节曾将 `REPORT` 切换为本地地址，执行本节前请先切回 Nexus 地址（本地目录模式不支持写接口，会返回 409）。

```bash
REPORT="$NEXUS/kapis/platform-inspection-report.nexus.kubesphere.io/v1alpha1"

# 1. 查看所有模板及状态（ready / stale / failed）；defaultTemplate 为默认模板指针，条目的 default 标出实际生效的模板
curl -sH "$AUTH" "$REPORT/templates" | jq .

# 2. 新建模板（name 须为 1–63 位小写字母、数字或 '-'，首尾为字母或数字），成功返回 201
jq -n --rawfile s ./my-templates/node-load.yaml '{name: "node-load", source: $s}' |
  curl -sH "$AUTH" -H 'Content-Type: application/json' \
    -X POST "$REPORT/templates" -d @-

# 3. 创建成功且同步后，查看模板详情并获取当前 version（用于乐观锁更新）
curl -sH "$AUTH" "$REPORT/templates/node-load" | jq .
VERSION=$(curl -sH "$AUTH" "$REPORT/templates/node-load" | jq -r '.version')

# 4. 更新模板（传 version 启用乐观锁，期间被他人改过返回 409；省略 version 则直接覆盖），成功返回 200
jq -n --rawfile s ./my-templates/node-load.yaml --arg v "$VERSION" '{source: $s, version: $v}' |
  curl -sH "$AUTH" -H 'Content-Type: application/json' \
    -X PUT "$REPORT/templates/node-load" -d @-

# 5. 删除模板，成功返回 204
curl -sH "$AUTH" -X DELETE "$REPORT/templates/node-load"

# 6. 设为平台默认模板，成功返回 204；{"scope": "builtin", "name": "generic"} 为内置模板
curl -sH "$AUTH" -H 'Content-Type: application/json' \
  -X PUT "$REPORT/default-template" -d '{"scope": "platform", "name": "node-load"}'

# 7. 取消平台默认模板，成功返回 204，报告回退到 generic
curl -sH "$AUTH" -X DELETE "$REPORT/default-template"
```

关键行为说明：
- **即时生效与 202 响应**：返回 `201`/`200`/`204` 时，服务内存中的模板表已经同步本次写入，后续报告请求可立即使用。若 watch 在 5 秒内未收到本次事件（如连接重连中），接口返回 `202 Accepted`，表示对象已保存，待 watch 同步后生效。
- **创建者与修改者**：经 Nexus 调用时，新建与更新以 `X-Remote-User` 记录创建者与最后修改者，模板列表与详情返回 `createdBy`、`updatedBy`。
- **409 冲突场景**：内置模板（`generic`）不可修改/删除/同名新建；名称已被占用；`version` 过期；租户模板已达上限；服务以 `templates.dir` 启动或关闭了 `templates.watch`。
- **删除影响**：删除不校验巡检任务引用；之后再请求该模板返回 `404`。删除的若是默认模板，报告回退到 `generic`。
- **设置默认模板**：只改写默认模板指针，不改动任何模板；请求体为 `{scope, name}`，指定的模板不存在或无法渲染（`failed`）时返回 `404`；`{scope: builtin, name: generic}` 指向内置模板。`DELETE /default-template` 取消指针。

### 8.2 方式二：通过 `kubectl` / Helm 直接管理 ReportTemplate

在报告服务所在命名空间（下例为平台巡检的 `service-platform-inspection`）创建 `ReportTemplate` 对象（完整示例见 [`examples/report-template.yaml`](../examples/report-template.yaml)）：

```yaml
apiVersion: inspection-report.nexus.kubesphere.io/v1alpha1
kind: ReportTemplate
metadata:
  name: platform.node-load    # platform.<模板名>
  namespace: service-platform-inspection
spec:
  source: |
    schemaVersion: 1
    defaultLanguage: zh
    title: 节点负载报告
    blocks:
      ...
```

设为平台默认模板时再创建指针（也可以调用 `PUT /default-template`）：

```yaml
apiVersion: inspection-report.nexus.kubesphere.io/v1alpha1
kind: ReportTemplateDefault
metadata:
  name: platform
  namespace: service-platform-inspection
spec:
  template: { scope: platform, name: node-load }
```

应用与验证：

```bash
kubectl apply -f report-template.yaml
# 几秒内自动通过 watch 生效，无需重启 Pod；可通过接口确认状态为 ready
curl -sH "$AUTH" "$REPORT/templates" | jq '.items[] | {name, status, default, issues}'
```

> **容错保护**：通过 `kubectl` 或 Helm 直接提交会跳过写接口校验。若新版本存在语法错误，服务会**保留上一个可用版本继续渲染**，并在 `GET /templates` 中将该模板标记为 `stale`（列出 `issues`）；若从未成功加载过，状态为 `failed`。

### 8.3 方式三：通过 Kustomize Overlay 管理随部署下发的模板

[`deploy/templates.yaml`](../deploy/templates.yaml) 中是随服务部署的 `ReportTemplate` 对象（目前为 `platform.customized`），[`deploy/kustomization.yaml`](../deploy/kustomization.yaml) 以一个不部署的辅助 ConfigMap 和 `replacements` 把 `deploy/templates/` 中同名文件的内容填入 `spec.source`。各交付环境应使用 Kustomize overlay 按需定制：

- **不需要 `customized`**：在 overlay 中通过 `$patch: delete` 移除（已存在的对象需手动 `kubectl delete` 或使用 `kubectl apply --prune`）：

  ```yaml
  apiVersion: kustomize.config.k8s.io/v1beta1
  kind: Kustomization
  resources:
    - ../../deploy
  patches:
    - patch: |-
        $patch: delete
        apiVersion: inspection-report.nexus.kubesphere.io/v1alpha1
        kind: ReportTemplate
        metadata:
          name: platform.customized
          namespace: service-platform-inspection
  ```

- **替换 `customized` 为本环境版本**：清单的辅助 ConfigMap 在清单构建完时已丢弃，overlay 要自带一个，再用 `replacements` 填入：

  ```yaml
  configMapGenerator:
    - name: overlay-template-sources
      files:
        - customized=templates/customized.yaml
      options:
        disableNameSuffixHash: true
        annotations:
          config.kubernetes.io/local-config: "true"
  replacements:
    - source:
        kind: ConfigMap
        name: overlay-template-sources
        fieldPath: data.customized
      targets:
        - select:
            kind: ReportTemplate
            name: platform.customized
          fieldPaths:
            - spec.source
  ```

- **随部署新增模板**：在 overlay 中加一个 `ReportTemplate` 对象（`spec.source` 可直接写入，或照上例从文件填入）。

> **注意**：重新执行 `kubectl apply -k` 会把清单管理的对象恢复为 Git/清单中的内容，覆盖经写接口或 `kubectl edit` 所做的在线修改。**长期保留的变更应写入 overlay；纯在线通过接口维护的模板不要放入部署清单。**

---

## 9. 运行限制与常见问题排查

### 9.1 默认限制与可调配置

所有限制均可在 `config.yaml` 或通过 `APP_` 环境变量（`__` 表示层级）调整：

| 限制项 | 默认值 | 配置键 / 环境变量 | 超限表现 |
| --- | --- | --- | --- |
| 单个模板大小 | 1 MiB | `templates.max_bytes` / `APP_TEMPLATES__MAX_BYTES` | 校验/加载失败 |
| 单次渲染超时 | 5 秒 | `render.timeout_seconds` / `APP_RENDER__TIMEOUT_SECONDS` | 截断后续积木，`notices` 中出现 `renderTimeout` |
| 单表达式执行预算 | 200,000 fuel | `render.fuel` / `APP_RENDER__FUEL` | 当前积木渲染为错误积木 |
| 单份报告最大积木数 | 2,000（含分组与错误积木） | `render.max_blocks` / `APP_RENDER__MAX_BLOCKS` | 超出部分不再渲染 |
| 单表行数 / `forEach` / `product` 上限 | 5,000 项 | `render.max_rows` / `APP_RENDER__MAX_ROWS` | 渲染为错误积木（表格可设 `limit` 规避） |
| Logo 解码大小上限 | 512 KiB | `render.max_logo_bytes` / `APP_RENDER__MAX_LOGO_BYTES` | 校验/加载失败 |
| HTTP 请求体上限 | 32 MiB | `server.max_body_bytes` / `APP_SERVER__MAX_BODY_BYTES` | 返回 `413` |

### 9.2 常见问题排查清单

| 现象 / 报错 | 常见原因 | 解决方法 |
| --- | --- | --- |
| 保存或预览报 `unknown field` | YAML 中拼错了字段名或使用了不支持的属性（结构开启了 `deny_unknown_fields`） | 对照 [`schemas/report-template.schema.json`](../schemas/report-template.schema.json) 检查字段拼写与大小写（驼峰命名，如 `schemaVersion`、`forEach`、`pdfOnly`）。 |
| `level must be 1 or 2` | `level` 表达式求值结果不是数字 `1` 或 `2` | 确保表达式只返回 `1` 或 `2`（如 `"2 if scope == 'cluster' else 1"`）。 |
| `... has more than 5000 items` | `table.rows`、`forEach` 或 `product()` 元素超过上限 | 为表格添加 `limit`（如 `limit: 200`），或在表达式中先过滤、聚合。 |
| 某块区域渲染为错误积木 | 过滤器参数不合法（如 `datetime` 格式无效、`percent` 精度 > 100）、类型不匹配或表达式耗尽 fuel | 查看错误积木中的 `path`（如 `blocks[2].blocks[0]`）和 `message`，结合 `POST /previews` 定位修正。 |
| `GET /templates` 中状态为 `stale` 或 `failed` | 通过 `kubectl`/Helm 写入了不合法的 YAML 或表达式 | 查看该条目的 `issues` 字段修复后重新 apply；推荐先用 `POST /previews` 校验再部署。 |
| 写接口返回 `409 Conflict` | 尝试修改内置 `generic`、名称已被占用、乐观锁 `version` 过期、租户模板数已达上限（默认 50），或服务运行在本地目录模式 | 确认模板名未冲突；先 `GET /templates/{name}` 获取最新 `version`；确认集群模式开启了 `templates.watch: true`。 |
| 导出 PDF 返回失败 | 巡检记录尚未结束（`phase` 非终态）、所有集群均失败无有效数据，或 `name` 超过 200 字符 | 先通过 `POST /reports` 检查 `failedClusters` 与 `task.phase`，确认至少有一个健康集群。 |
| 通过接口修改的模板过段时间被还原 | 该模板同时由 `deploy/kustomization.yaml` 管理，重新 `kubectl apply -k` 覆盖了在线修改 | 将长期修改写入 Kustomize overlay，或把该模板从清单中移除后纯接口维护。 |
