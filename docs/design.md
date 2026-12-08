# 巡检报告服务设计

> 本仓库的整体设计。Nexus Console 侧的契约与分期见其[巡检服务规格](https://github.com/kubesphere/kubesphere-nexus-console/blob/main/docs/specs/inspection-service.md)与[实施计划](https://github.com/kubesphere/kubesphere-nexus-console/blob/main/docs/plans/inspection-service.md)。

状态：第一期的报告服务已实现（求值引擎、数据规范化、内置 `generic` 与随部署清单下发的 `customized` 模板、JSON Schema、PDF、模板 watch、限制、报告与预览接口），已以 `APIService` 注册到 Nexus；第二期的模板写接口与默认模板接口已实现；控制台尚未改为提交记录数据，`generic` 与 `customized` 尚未用真实巡检记录核对。模板的写法见[报告模板编写指南](./templates.md)。

已拆分为报告模板服务与 PDF 渲染服务（交付第 1 步，Nexus Chart 尚未加入 PDF 渲染服务）；模板已改存 CRD，默认模板改为指针并记录创建者与修改者（交付第 2 步）；集群巡检的租户路由、租户模板与 `{scope, name}` 引用已实现（交付第 3 步，services-museum 尚未拆出两个巡检 Chart），见[拆分与租户模板](#拆分与租户模板)。下文的「报告服务」指报告模板服务，PDF 由 PDF 渲染服务生成。术语见 [CONTEXT.md](../CONTEXT.md)。

## 背景

Nexus 巡检服务的巡检报告由 KubeEye 的巡检结果生成。现状（Nexus Console [kubesphere/kubesphere-nexus-console#493](https://github.com/kubesphere/kubesphere-nexus-console/pull/493)）：

- 控制台在前端登记 `customized` 与 `generic` 两个报告模板，按 `GET report-config` 的展示模式二选一，组装出同一份报告文档后渲染页面，并拼成 Typst 源文件提交后端生成 PDF。
- `customized` 依赖 KubeEye 的 `type=customized` 视图。该视图由 KubeEye apiserver 在读取时用 Go 计算（[`pkg/output/json.go`](https://github.com/kubesphere/kubeeye/blob/8d8e84dfa1378cafbc71fd3f439f979fad8425dd/pkg/output/json.go)，`release-1.0`），指标名单写死；新增的 PromQL 规则不进入该视图。节点就绪状态由读取时现查集群节点得到，不来自巡检结果。
- KubeEye 的 `type=json`（[`pkg/server/api/inspectResult.go`](https://github.com/kubesphere/kubeeye/blob/8d8e84dfa1378cafbc71fd3f439f979fad8425dd/pkg/server/api/inspectResult.go)）原样返回落盘的完整 `InspectResult`，只有单条读取支持。
- 旧扩展组件的 `kube-eye-export-server`（`/api/report` 接收 Typst 源文件，`/api/client_config` 返回 `report_display_mode` 与 `report_title`）不提供模板能力。

结论：新增或调整报告内容都要改代码并重新部署。

## 目标

- 报告内容与版式由报告模板描述。新增、修改模板只更新配置，不改代码，不重新部署。
- 定制深度：
  - L1 呈现：章节显隐与顺序、标题、列名、多语言文案、封面信息。
  - L2 数据绑定：绑定巡检结果字段，格式化、阈值标红、排序、Top N、过滤。
  - L3 计算：跨集群聚合、派生值、条件文本。
  - L4 新数据：新增一条巡检规则后，不改代码即可在报告中展示其结果。
- 原有的 `customized` 与 `generic` 改写为模板，代码中不保留专用组装逻辑。

## 非目标

- 跨巡检记录的汇总或趋势报表。
- 图表。
- 模板内嵌 Typst 主题（保留为后续扩展）。
- 定时生成并发送报告。这是已知的后续需求；报告服务不读取数据，届时由调度方取数后提交给报告服务。

## 语义

- 巡检报告是巡检结果的视图。记录只保存 KubeEye 原始结果；模板修改后对全部记录立即生效。需要留档时以导出的 PDF 为准。
- 报告数据只来自已保存的巡检结果，渲染时不现查集群。原 `customized` 的节点就绪状态改由内置规则组中的 PromQL 规则（如 `kube_node_status_condition`）采集。

## 架构

```
Nexus Console ──① 读取记录、巡检任务、type=json 原始结果──▶ Nexus 巡检 API
      │
      └──② 提交 { task, plan, results } ──▶ Nexus（APIService 转发）
                                                  │
                                                  ▼
                                    inspection-report-server（报告模板服务）
                                       │ watch / 读写            │ ③ 导出：POST /pdf { name, document }
                                       ▼                         ▼
          ReportTemplate（平台模板，含随部署下发的      report-pdf（PDF 渲染服务，
          customized）、ReportTemplateDefault（默认     随 Nexus 部署，集群内访问）
          模板指针）+ 镜像内置 generic
```

报告服务不调用 Nexus 巡检 API，只在导出时调用 PDF 渲染服务；记录数据由控制台从 Nexus 巡检 API 读取后原样提交（KubeEye 原始对象，不做转换）。报告服务的职责：

- 把提交的记录、巡检任务与各集群的原始结果规范化为数据上下文。
- 按模板求值，输出 `ReportDocument`。
- 导出时把 `ReportDocument` 交给 PDF 渲染服务，由它生成 Typst 并编译 PDF（[ADR 0001](./adr/0001-split-at-the-report-document.md)）。PDF 渲染服务不可达、超时或不接受文档版本时，导出返回 503。
- 维护模板：内置模板、`ReportTemplate` 中的平台模板与租户模板、校验、回退与默认模板。
- 资源限制。

报告服务不做认证与授权，也不检查 `Authorization`：能否读取记录由控制台访问 Nexus 巡检 API 时判断，能否调用报告服务由 Nexus 鉴权判断。服务只以 ClusterIP 暴露，以 `APIService` 注册到 Nexus（平台巡检 group `platform-inspection-report.nexus.kubesphere.io`，集群巡检 `cluster-inspection-report.nexus.kubesphere.io`，version 都是 `v1alpha1`）后经 Nexus 转发访问。Nexus 原样转发 `/kapis/{group}/{version}/...` 路径，不剥前缀，因此接口挂在 `server.base_path` 下，默认即平台巡检的前缀。唯一的例外是租户路由的记录检查：租户只能提交本租户的记录，见[接口](#接口)。

控制台只渲染 `ReportDocument`，不感知模板。

## 报告模板

### 存储

- 镜像只内置通用模板 `generic`，只读，随版本升级，保留该名称。它是兜底：没有平台模板、平台模板从未成功加载，或本地不连接 Kubernetes 启动时，仍有模板可用。需要定制时复制为平台模板，副本不随升级变化。
- `customized` 依赖 cmft 规则组，只适用于部分环境，因此不编译进镜像，作为平台模板下发：内容在 `deploy/templates/customized.yaml`，`deploy/kustomization.yaml` 把它填入 `deploy/templates.yaml` 中的 `ReportTemplate/platform.customized`。各环境可在 overlay 中删除、修改或替换它，也可按同样方式增加其他模板。
- 平台模板与租户模板存为报告服务所在命名空间的命名空间级 CRD `ReportTemplate`（group `inspection-report.nexus.kubesphere.io`、version `v1alpha1`，[ADR 0002](./adr/0002-templates-as-a-crd.md)），对象名 `platform.<模板名>` 或 `tenant.<租户>.<模板名>`，内容在 `spec.source`。模板名为 DNS label（1 至 63 个小写字母、数字或 `-`，不含 `.`），租户名为 DNS subdomain，因此对象名按最后一个 `.` 无歧义地拆分。报告服务 watch 这些对象，变更秒级生效；名字不合规则的对象忽略。内置模板名在每个范围都保留。
- 租户的模板与默认模板指针带指向 Nexus `Tenant`（`tenant.nexus.kubesphere.io/v1alpha1`，集群级）的 ownerReference（不设 `blockOwnerDeletion`），删除租户时由垃圾回收一并删除。写入前读取 `Tenant` 取其 UID，租户不存在时返回 404，因此服务账号需要集群级的 `get tenants`。每个租户的模板数以模板表计数，上限 `tenant_templates.max_per_tenant`（默认 50），超出时新建返回 409；并发新建可能略微超出，上限只为约束内存。
- 默认模板由指针 `ReportTemplateDefault` 指定：平台的名为 `platform`，租户的名为 `tenant.<租户>`，`spec.template` 为 `{scope: builtin | platform | tenant, name}`，`tenant` 只用于租户指针，指本租户的模板。报告依次使用租户指针、平台指针与内置 `generic`：指针缺失，或指向的模板不存在、无法加载时落到下一级。指针不随模板删除而改变，同名模板再次创建后重新生效。
- 新建与修改时，以 Nexus 转发的 `X-Remote-User` 记录创建者与最后修改者（注解 `inspection-report.nexus.kubesphere.io/created-by`、`updated-by`），默认模板指针记录设置者。该请求头不带签名，只能用于记录，可信的前提是只有 Nexus 能访问报告服务（见 NetworkPolicy）。
- CRD 放在巡检 Chart 的 `crds/` 目录，Helm 只在不存在时创建、从不升级，所以 schema 保持宽松：`spec` 保留未知字段，`scope` 是字符串而非枚举，已预留 `status` 子资源。CRD 由 `crates/report-template/src/template/crd.rs` 生成到 `deploy/crds/`。
- 交付工程师可用 Helm values 为客户提供模板；平台管理员在控制台维护（第二期）。

### 校验与回退

- 经报告服务保存时校验 YAML 结构（JSON Schema）与表达式语法，校验失败拒绝保存。用记录试算由保存前的预览完成，保存接口不接收记录。
- 经 kubectl 或 Helm 直接修改时跳过保存校验。加载失败的模板保留上一个可用版本（服务重启后无可用版本时视为不可用），模板列表标出错误。

### 格式

YAML 描述结构，表达式使用 [MiniJinja](https://github.com/mitsuhiko/minijinja)。文本字段（标题、列名、单元格等）按 MiniJinja 模板渲染；表达式字段（`when`、`forEach`、`rows`、`alert`、`vars`、写成字符串的 `level`）是一个表达式，带不带 `{{ }}` 均可，保留结果的类型。字段的完整定义见 `schemas/report-template.schema.json`，写法见[报告模板编写指南](./templates.md)，示例见 `examples/report-template.yaml`。

为了让 `customized` 不依赖专用代码，模板语言在积木之外提供了三项通用能力：

- `vars`：在顶层、`section`、表格行和摘要行的作用域中定义具名中间值。
- 表格的 `forEach`：把各项的行合并成一张表，例如跨集群汇总。
- `level` 可写成表达式，例如按巡检变体决定标题层级。

### 积木

| 积木           | 用途                                              |
| -------------- | ------------------------------------------------- |
| `section`      | 分组；`when` 条件，`forEach` 循环（如按集群重复） |
| `heading`      | 一级或二级标题                                    |
| `table`        | 表格；`rows`、`columns`、排序、`limit`、空表文案  |
| `lines`        | 摘要文本行，部分片段可标为异常                    |
| `descriptions` | 键值摘要，如集群总数、异常数                      |

- 每个积木支持 `when` 与 `pdfOnly`；`section`、`table`、摘要行支持 `forEach` 与 `vars`。
- 单元格样式只有异常标红（`alert`）。
- 原 `rules` 积木由 `table` 表达。
- 封面、页眉页脚、目录不是积木，由 `pdf` 参数控制。

### 多语言

- 每个模板自带 `messages`，正文用 `t('key')` 引用。
- 缺少当前语言时先回退到基础语言（`zh-CN` → `zh`），再回退到 `defaultLanguage`。
- 内置模板自带中英文文案，不依赖控制台语言包。

### PDF 版式

版式固定，模板只提供参数：纸张（保存时按 Typst 的纸张名校验）、主色、字体（`pdf.font`，镜像已有字体，排在内置字体之前，缺字时由内置字体补足）、logo（data URI，大小有上限）、单位名称、页眉页脚文字、是否生成封面与目录。报告内容以 Typst 字符串字面量写入，不作为 Typst 标记解析。

版式与字体都在 PDF 渲染服务中；报告模板服务的镜像不带 Typst 与字体，保存模板时按 `report-document` 中与 Typst 一致的纸张名单校验纸张。PDF 渲染服务按保存模板时同样的规则再检查收到的纸张与 logo，因为文档经网络传入。

PDF 渲染服务启动时加载 Typst 内置字体和 `fonts.dirs` 下的字体。目录中的字体文件以 mmap 映射而不读入堆内存：Noto CJK 这类字体集单个文件有几十 MB，映射后只有 Typst 实际访问的页（解析字体表、首次使用时计算哈希、导出时取字形）进入内存，且属于可回收、可共享的页缓存。代价是字体目录必须只读：映射期间原地修改文件（截断或覆写内容）违反 `Mmap::map` 的安全约定，截断会使进程收到 SIGBUS，覆写会改动 Typst 视为不可变的字节。

## 数据上下文

```yaml
schemaVersion: 1
lang: zh
timezone: "+08:00" # 请求的时区，datetime 过滤器使用
scope: platform | cluster
task: { name, plan, phase, startTime, endTime }
plan: { name, ruleGroups: [...] }
clusters:
  - name: host
    provider: null
    error: null # 该集群结果读取失败时的说明，其余字段为空
    ruleTotal: { promQL: 25, component: 2 } # KubeEye inspectRuleTotal
    prometheus: # 按规则名索引
      node_load_15:
        rule: "..."
        level: warning
        assert: true
        rawDataEnabled: false
        samples:
          [{ labels: { node: n1 }, value: 0.53, rawValue: "0.53", metricName, timestamp, raw }]
    opa: ... # 其余结果类型保留 KubeEye 原始字段，没有该类型结果时为 null
    nodeInfo: [...]
    fileChange: [...]
    fileFilter: [...]
    sysctl: [...]
    systemd: [...]
    command: [...]
    component: [...]
    serviceConnect: [...]
    status: { ... } # KubeEye InspectResult.status
findings: # 所有集群、所有结果类型拉平后的统一问题列表
  - { cluster, type, name, level, message, node, namespace, resource, details }
```

- Prometheus 结果在 KubeEye 中是 `{"label"="v", "value"="…"}` 形式的字符串（[`pkg/inspect/prometheus_inspect.go`](https://github.com/kubesphere/kubeeye/blob/8d8e84dfa1378cafbc71fd3f439f979fad8425dd/pkg/inspect/prometheus_inspect.go) 的 `toString`），由报告服务按 Go 的引号规则解析为结构化样本。无法解析的值记为 `null` 并保留原文。KubeEye 把每个返回的样本都记为 `assert: true`。
- `findings` 的 `type` 使用 KubeEye 的规则类型（`opa`、`promQL`、`filechange`、`filefilter`、`sysctl`、`systemd`、`customcommand`、`nodeinfo`、`serviceconnect`、`component`），与 `ruleTotal` 的键一致；各类型特有的字段放在 `details`。
- 读取 Prometheus 结果的通用函数：`samples`、`metric`、`top`、`top_across`、`rules`、`has_metric`、`sample_count`、`ratio`、`product`。
- 格式化过滤器：`percent`、`fixed`、`quantity`（与控制台原 TypeScript 实现的单位和舍入一致，包括 `toFixed` 的进位方式）、`bytes`、`dash`、`num`、`avg`、`datetime`、`duration`，以及 MiniJinja 自带的过滤器。
- 数据上下文以 JSON Schema 定义并带版本号。

## ReportDocument

- 以本仓库由 `schemars` 从 serde 类型生成的 JSON Schema 为准，带 `schemaVersion`。控制台据此生成或校对 TypeScript 类型。
- 起点为 Nexus Console 现有的[报告文档模型](https://github.com/kubesphere/kubesphere-nexus-console/blob/9ae4d66eca026f80d76df274a8aa1ae977bc63e8/packages/service-inspection/src/features/tasks/models/report-document.types.ts)：`language`、`title`、`subtitles`、`blocks`。在此基础上增加：
  - `descriptions` 积木。
  - `section`：保留分组与 `cluster` 标识，供页面提供集群选择。
  - `error` 积木：替代求值失败的积木，含错误信息与模板中的位置。
  - `failedClusters`：结果读取失败的集群，控制台导出前据此确认。
  - `notices`：如渲染超时（`renderTimeout`）、logo 无法使用。
  - `pdf`：版式参数，页面忽略。
- 控制台遇到不认识的积木类型显示「不支持的内容」占位，其余照常。新增积木类型仍需控制台发版；模板只能使用已发布的积木。

## 出错与限制

- 运行时错误只影响出错的积木，替换为 `error` 积木。重复的分组逐项求值，某一项出错（如某个集群的数据使标题求值失败）只替换该项，位置带上迭代序号。读取不存在的字段视为空值。导出时提示报告中有出错的积木。
- 每次渲染限制超时 5 秒、积木数与表格行数上限，每个表达式另有 MiniJinja 执行预算（fuel）；单个模板（含 logo）不超过 1 MiB。超限的积木按运行时错误处理。
- 每个积木只在生成时计数一次，错误积木同样计数，分组展开时逐项计数，达到上限即停止展开。每个文本与表达式求值前都检查截止时间，超时后其余内容省略，并在 `notices` 中以 `renderTimeout` 提示。表格达到 `limit` 后不再读取其余的行。`product` 等生成列表的函数同样受行数上限约束。
- 模板保存前按声明的格式解码 logo：PNG 与 JPEG 宽高不超过 4096 像素。SVG 按 Typst 导出时的选项解析，不读取引用的文件，拒绝解压后大小没有上限的压缩 SVG（包括内嵌的）。SVG 以矢量嵌入 PDF，但 Typst 的 PDF 后端 krilla 会解码内嵌的位图（PNG、JPEG、GIF、WebP），并用 resvg 栅格化带滤镜的分组。krilla 按滤镜区域在当前内容流中的显示大小放大 4 倍栅格化，每边最多 5000 像素；透明度、蒙版、隔离、混合模式的分组以及蒙版、复杂裁剪路径和图案的内容各自绘制在新的内容流里，从单位变换重新计算，不受外层缩放影响。resvg 在这张位图上再栅格化嵌套的滤镜（包括任意层嵌套的蒙版中的滤镜；裁剪路径只按形状绘制，其中的滤镜不栅格化），每个不超过位图面积的 25 倍。校验按同样的规则估算：logo 以封面上的高度 36pt（`pdf::LOGO_HEIGHT`，页眉为其一半）计算显示大小，内嵌位图按 PNG、JPEG 的规则解码，与滤镜的栅格化像素合计不超过 4096 × 4096。测试 `bounds_filters_by_what_export_rasterizes` 用真实导出的 PDF 核对估算，升级 Typst 后若 krilla 的规则变化会失败。校验时不加载字体，滤镜范围只由文字决定的分组会被低估。校验使用一次性的解码器，不使用 Typst 进程级的解码缓存，避免预览不断累积图片。纸张名按 Typst 的规则不区分大小写，输出时转为小写。过滤器参数不合法（如未知的时间格式、超出 0–100 的小数位数）按运行时错误处理。

## 缓存

不缓存。记录数据由请求提交，按记录名缓存会让伪造的数据污染他人看到的报告；渲染本身在毫秒到秒级，原先缓存省下的主要是多集群结果的读取，这部分开销已不存在。

## 接口

路径相对 `server.base_path`（默认 `/kapis/platform-inspection-report.nexus.kubesphere.io/v1alpha1`），探针 `/healthz`、`/readyz` 在根路径。参数都在 JSON 请求体中，不接受查询参数；请求体的 JSON Schema 见 `schemas/*-request.schema.json`。

`server.base_path` 下是平台路由。`tenant_templates.enabled` 打开时（只有集群巡检），同一组接口另挂在租户路由 `{base_path}/tenants/{tenant}/services/{tenant_templates.service}` 下（服务默认 `cluster-inspection`），Nexus 对这类路径按租户范围鉴权。两种路由的差别：

- 平台路由的模板写接口与默认模板接口作用于平台模板与平台指针；租户路由的作用于本租户模板与租户指针。
- `GET /templates` 在平台路由列出内置与平台模板，在租户路由另含本租户模板，条目带 `scope`，按范围再按名称排序。`GET /templates/{name}` 在平台路由读内置与平台模板，在租户路由只读本租户模板；租户路由另有只读的 `GET /platform-templates/{name}` 读取内置与平台模板，供复制为租户模板。
- 两种路由都接受任何记录，不校验记录所属租户：KubeEye 的巡检任务不带租户标签，前端经 Nexus 的 `/tenants/{tenant}/services/cluster-inspection/fleets/{fleet}/...` 代理读取记录，由目标 KubeSphere 鉴权；请求体由调用方构造，按其中的字段校验也无法阻止伪造。报告服务只渲染调用方提交的数据，不读取其他巡检数据。
- 路径中的租户名不是 DNS subdomain 时返回 404。

| 接口                                  | 请求体                                                    | 返回 / 用途                                            | 分期   |
| ------------------------------------- | --------------------------------------------------------- | ------------------------------------------------------ | ------ |
| `POST /reports`                       | `{ task, plan?, results, scope?, lang?, tz?, template? }`，`template` 为 `{ scope, name }` | `ReportDocument`                                       | 第一期 |
| `POST /reports/export`                | 同上，另加 `name`                                         | `application/pdf`                                      | 第一期 |
| `POST /contexts`                      | `{ task, plan?, results, scope?, lang?, tz? }`            | 数据上下文，供模板作者对照字段                         | 第一期 |
| `POST /previews`                      | 同 `/contexts`，另加 `source`（模板 YAML）                | 用未保存的模板试算，返回 `ReportDocument`              | 第一期 |
| `GET /templates`                      | -                                                         | 模板列表：名称、范围、显示名、内置、默认、状态与错误、`createdBy`、`updatedBy`；另有本路由的默认模板指针 `defaultTemplate` | 第一期 |
| `GET /templates/{name}`               | -                                                         | 模板内容                                               | 第一期 |
| `GET /platform-templates/{name}`      | -                                                         | 仅租户路由：内置或平台模板的内容                       | 第 3 步 |
| `POST /templates`                     | `{ name, source }`                                        | 校验后新建本路由的模板，201；未生效时 202              | 第二期 |
| `PUT /templates/{name}`               | `{ source, version? }`                                    | 校验后更新，`version` 过期时 409；未生效时 202         | 第二期 |
| `DELETE /templates/{name}`            | -                                                         | 删除本路由的模板，204；未生效时 202                    | 第二期 |
| `PUT /default-template`               | `{ scope, name }`                                         | 设置本路由的默认模板，204；未生效时 202                | 第二期 |
| `DELETE /default-template`            | -                                                         | 取消本路由的默认模板，204；未生效时 202                | 第 3 步 |

- `task`、`results` 必填（没有集群结果时显式传 `[]`），`plan` 可省略。三者是控制台从 Nexus 巡检 API 读到的原样数据：`GET tasks/{name}` 的记录、`GET plans/{plan}` 的巡检任务、`GET tasks/{name}/report?type=json` 的 `items`。不认识的字段忽略；`results[].result` 只接受对象或 `null`，类型不符（如多序列化一次成为字符串）时返回 422。
- `scope` 为 `platform`（默认）或 `cluster`，只决定数据上下文的 `scope`。
- `lang` 默认 `zh`；`tz` 如 `+08:00`，默认 UTC，用于报告中的时间。
- 请求体不超过 `server.max_body_bytes`（默认 32 MiB），超出返回 413。
- 导出以 `name` 作为 PDF 的文件名与报告标题，与控制台原导出一致；模板的 `title` 只是默认名称。`task.status.phase` 不是 `Succeeded` 或 `Failed` 时返回 409；没有任何集群有可用结果时同样返回 409。集群是否可用与报告的 `failedClusters` 口径一致：带非空 `error` 或没有 `result` 的集群不可用（包括平台巡检的 global 集群失败）。部分集群失败时照常导出，由控制台据 `failedClusters` 先行确认。
- 导出的 PDF 含出错积木时，响应带 `x-report-has-errors: true`。
- 失败时返回带 `message` 的 JSON，包括无法解析的请求体；模板不合法时另带 `issues`（位置与原因）。
- 模板写接口：报告服务以自身服务账号写 `ReportTemplate`，谁能调用由 Nexus 入口鉴权决定；`X-Remote-User` 只记入注解，不用于授权。因此报告服务只能由 Nexus 访问：部署清单带 NetworkPolicy，只放行 `kubesphere-nexus-system` 中 `app: ks-nexus-apiserver` 的 Pod，防止其他工作负载绕过 Nexus 借用服务账号或冒充用户。新建时写入创建者与修改者；更新以 merge patch 只替换 `spec.source` 并写入修改者（没有该请求头时清除修改者，而不是保留上一位的），不触及 `spec` 中的其他字段，新版本加入的可选字段不会被旧版本的更新抹掉；patch 带读取时的资源版本作前置条件，防止覆盖并发的修改；请求带 `version` 且与读取的版本不同（包括空字符串）时直接返回 409。删除以读取时的资源版本和 UID 作前置条件。正在删除（带 `deletionTimestamp`，如有 finalizer）的对象视为不存在，watch 与重新列举也不再加载它。内存中的模板表只由 watch 按 Kubernetes 的变更顺序更新，写接口不直接修改它：写入成功后等待 watch 送达本次写入再返回：新建、更新按资源版本（模板表当前即为该版本也算送达，无变更的保存不产生事件），删除按被删除时的资源版本（删除以它为前置条件）。因此响应之后的请求看到的是本次写入或更晚的变更，迟到的响应也不会把模板表退回旧版本、删掉重建的模板或恢复已删除的模板。watch 与重新列举按 UID 区分同名的新旧对象：同名重建视为旧对象已删除，新对象不沿用旧对象最后可用的版本。watch 超过 5 秒仍未送达时返回 202，表示写入已保存但尚未生效。`PUT`、`DELETE` 的模板名不合法时返回 404。内置模板名不可新建、更新或删除（409）；以 `templates.dir` 读取模板或关闭 watch 时没有可写的存储，写接口返回 409。
- 默认模板接口：指定的模板须在模板表中且能渲染（无法加载的模板设为默认也会被跳过，没有意义），否则返回 404；`scope` 为 `tenant` 时指本租户的模板，平台路由上返回 400。以 server-side apply（field manager `inspection-report-server`）创建或改写本路由的指针（`ReportTemplateDefault/platform` 或 `tenant.<租户>`，后者带指向 `Tenant` 的 ownerReference）的 `spec.template` 与设置者注解，一次请求完成，不改动任何模板，也不需要串行。没有 `X-Remote-User` 时不带设置者注解，只清除本服务先前写入的设置者；其他 field manager（如 kubectl）写入的设置者保留。经 Nexus 的请求都带该请求头，此时会强制覆盖设置者。随后等待 watch 送达指针的新版本，送达返回 204，超时返回 202。`DELETE /default-template` 以读取时的资源版本与 UID 为前置条件删除本路由的指针，等待 watch 送达删除后返回 204（指针本不存在时直接 204，并发修改时 409），报告随即落到下一级默认模板。`GET /templates` 的 `defaultTemplate` 返回本路由的指针（`scope`、`name`、`updatedBy`，未设置时为 null），条目的 `default` 标出实际生效的模板：租户路由没有租户指针时为平台默认模板。

## 模板选择

- 请求以 `template: {scope, name}` 指定模板，未指定时依次使用租户默认模板（租户路由）、平台默认模板与 `generic`。指定的模板不存在或无法加载时返回 404，由控制台提示后决定是否改用默认模板；平台路由指定 `tenant` 时返回 400。报告文档的 `template` 带 `scope`。
- 报告服务不读取巡检任务上的任何注解。巡检任务如何记录所选模板（如注解 `inspection.nexus.kubesphere.io/report-template`）由控制台与 Nexus 决定，控制台读出后作为 `template` 提交。
- 平台巡检与集群巡检各有一份报告模板服务，各管各的平台模板。集群巡检的平台模板对所有租户可见，租户模板只对本租户可见。模板可按数据上下文的 `scope` 调整内容。

## 依赖方

### Nexus 后端

- 以 `APIService` 转发报告服务，鉴权决定谁能调用报告、预览与模板接口。平台路由没有入口角色，只对拥有全部权限的角色（如 `global-admin`）开放。租户路由按租户角色鉴权，清单见 `deploy/roletemplates.yaml`：RoleTemplate `cluster-inspection-report-view`（查看与导出报告、读模板）与 `cluster-inspection-report-manage`（写租户模板与默认模板），由集群巡检的 BuiltinRole 按名称聚合，`cluster-inspection-viewer` 得到前者，`cluster-inspection-admin` 得到两者；没有这两个角色的成员无权访问。
- 提供每个集群原始 `InspectResult` 的透传，暂定 `GET tasks/{name}/report?type=json` 返回 `{ items: [{ cluster, provider?, result?, error? }] }`。KubeEye 只有单条读取支持 `type=json`，后端按记录的集群逐个读取。
- 若控制台以巡检任务注解记录所选模板，巡检任务的创建与编辑接口需保存并返回该注解。

### Nexus Console

- 记录详情与导出改为：从 Nexus 巡检 API 读取记录、巡检任务与 `type=json` 结果，原样提交给报告服务，渲染返回的 `ReportDocument` 或下载 PDF。删除前端模板、Typst 组装、`GET report-config` 与旧的 `POST reports`。
- 创建巡检任务与编辑设置的「巡检规则组」步骤增加选填的「报告模板」。
- 第二期：平台巡检侧栏增加「报告模板」菜单（仅平台控制台），提供列表、查看、复制、YAML 新建与编辑、删除（被巡检任务引用时提示）、设为默认、选择记录预览与查看数据。

## 兼容性

- 旧服务 `kube-eye-export-server` 冻结。KSE 中的 KubeEye 扩展继续使用旧镜像，行为不变。
- 本仓库从旧服务复制 axum、`typst-as-lib` 与 figment 的骨架，不带 Git 历史；去掉静态文件服务与 `client_config`。
- 旧服务的配置热加载只监听工作目录下的 `configs/`，不覆盖 `/etc/kube-eye-export-server/`；新服务改用 Kubernetes watch，不沿用该机制。

## 交付

| 分期   | 内容                                                                                                                                                                                      |
| ------ | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| 第一期 | 报告服务：引擎、数据规范化、`generic` 与 `customized` 模板、JSON Schema（含请求体）、PDF、ConfigMap watch 与回退、限制、报告与预览接口。Nexus：上述后端依赖。控制台：读取记录数据并提交、渲染 `ReportDocument`、巡检任务选择模板 |
| 第二期 | 模板写接口与默认模板接口；控制台「报告模板」菜单与预览                                                                                                                                    |

`ReportDocument` 的 JSON Schema 确定后，控制台可先用模拟数据开工，与报告服务、Nexus 后端并行。

## 验证

- 现状：`crates/report-template/tests/report_templates.rs` 以手工构造的 cmft 风格记录为夹具，逐格对比 `deploy/templates/customized.yaml` 与控制台 TypeScript 实现在同一数据上的输出（单位、舍入、etcd 无数据时的回退、最高使用率的取舍），`generic` 对比概览与各类型区块。`crates/report-template/tests/api.rs` 以提交的记录数据覆盖接口、模板选择、请求校验与大小上限、经进程内 PDF 渲染服务的导出与预览，以及 PDF 渲染服务不可用时的 503；`crates/report-pdf/tests/api.rs` 覆盖 PDF 渲染服务的版本、请求与文档检查。
- 待完成：从真实集群采集若干份 cmft 规则的 `type=json` 原始结果替换手工夹具，预期值取 KubeEye `customized` 视图经控制台现有组装逻辑得到的报告文档。删除控制台前端实现前必须通过。
- 模板引擎覆盖：表达式原生类型、`when`/`forEach`/`vars`、多语言回退、积木级错误、资源上限、加载失败回退。

## 模板与原实现的差异

- 节点就绪状态：原实现读取报告时现查集群节点；现由 cmft 规则组中名为 `nodes_total`、`nodes_ready`、`nodes_unschedulable`、`nodes_not_ready` 的 PromQL 规则提供（参考查询见 `deploy/templates/customized.yaml` 开头）。规则组补充这些规则前，该表显示 `-`。
- Prometheus 规则：原实现为每条规则排一个三行的规则表；现合并为一张「规则名称 / 规则 / 结果」表，多个结果在单元格内换行。
- `generic`：KubeEye 的 HTML 报告不含系统组件区块，现增加该区块，列出检查失败的组件；文件变更区块按列名顺序输出名称与路径（KubeEye 原实现两列内容颠倒）；区块顺序固定为 opa、promQL、filechange、filefilter、sysctl、systemd、customcommand、nodeinfo、serviceconnect、component。自定义命令区块的列（name、nodeName、command、value）尚未与 KubeEye 核对。

## 决策记录

| 决策                                      | 主要理由                                                                |
| ----------------------------------------- | ----------------------------------------------------------------------- |
| 求值在报告服务（Rust）而非浏览器或 BFF    | 单一求值器；支持预览与后续定时生成；BFF 只做代理、认证与元数据          |
| 数据源改为 `type=json` 原始结果           | `customized` 视图的指标名单写死在 Go 中，无法满足 L4                    |
| 记录数据由控制台读取后提交                | 报告服务保持独立，不依赖巡检 API；授权只在 Nexus 一处；可单独测试与复用 |
| 模板存 CRD 并 watch，默认模板为指针       | kubectl/Helm 与控制台两条路径都可用；秒级生效；RBAC 只授予模板资源；租户默认可指向平台模板，见 [ADR 0002](./adr/0002-templates-as-a-crd.md) |
| 只内置 `generic`，`customized` 随部署下发 | 环境专用的模板可按环境增删改；漏配或加载失败时仍有通用模板兜底          |
| 模板写接口用服务自身身份写模板对象        | 授权只在 Nexus 入口一处；调用者身份只记录，不授权                       |
| YAML 积木 + MiniJinja 表达式              | 有成熟 Rust 实现与沙箱；运维熟悉 Jinja；避免整份 Typst 模板的双重语义   |
| `ReportDocument` 以 JSON Schema 为契约    | Rust 生成、TypeScript 消费，类型可校对                                  |
| 一次性切换，不并存                        | 后端未交付，现有前端实现没有真实用户                                    |
| 模板由请求显式指定                        | 报告服务不认识巡检任务的约定；选择规则留在控制台                        |
| 不缓存报告                                | 数据来自请求，按名字缓存不安全；读取开销已不在报告服务                  |
| 新仓库，旧服务冻结                        | Nexus 与 KSE 的生命周期分离，KubeEye 扩展不受影响                       |

## 待确认

- `type=json` 透传接口的最终路径与形状。
- 权限暂定：平台管理员可以访问平台巡检与集群巡检；租户只能使用集群巡检，平台模板只读。租户管理员默认拥有全部权限，其他成员由租户管理员授予。

## 拆分与租户模板

决策与取舍见 [ADR 0001](./adr/0001-split-at-the-report-document.md)、[ADR 0002](./adr/0002-templates-as-a-crd.md)。

### 服务

- **PDF 渲染服务**（镜像 `report-pdf`）：随 Nexus Chart 部署一份，只接收报告文档、输出 PDF。不注册 `APIService`，NetworkPolicy 只放行报告模板服务的 Pod，限制并发编译数；同时接受当前与上一个 `schemaVersion`。
- **报告模板服务**（镜像 `inspection-report-server`）：`platform-inspection` 与 `cluster-inspection` 两个 Chart 各带一份，以 values `tenantTemplates.enabled` 区分，只有集群巡检打开。group 分别为 `platform-inspection-report.nexus.kubesphere.io` 与 `cluster-inspection-report.nexus.kubesphere.io`。导出时按 `pdf.url`（默认 `http://report-pdf.kubesphere-nexus-system.svc:8080`）在集群内调用 PDF 渲染服务，不可用时返回 503。
- 仓库改为 Cargo workspace：`report-document`、`report-pdf`、`report-template`。

### 模板

- 三层：内置模板（只有 `generic`）、平台模板、租户模板（只在集群巡检）。模板由（范围，名称）确定，名称只在同一范围内唯一；租户对平台模板只读，可复制为租户模板（控制台读取后新建，无专用接口）。
- 默认模板：租户默认 → 平台默认 → `generic`。租户默认可指向本租户模板或平台模板；指向的模板被删除时回落到下一级。
- 存储：命名空间级 CRD `ReportTemplate`，对象名 `platform.<name>`、`tenant.<tenant>.<name>`；默认模板指针 `ReportTemplateDefault`，对象名 `platform`、`tenant.<tenant>`。租户的对象带指向 `Tenant` 的 ownerReference。CRD 放在两个 Chart 的 `crds/` 目录。全部 watch，每个租户的模板数上限默认 50，可配置。
- 以 Nexus 转发的 `X-Remote-User` 在对象注解中记录创建者与修改者，模板列表展示。
- 不从 ConfigMap 迁移。`customized` 由集群巡检 Chart 以 `lookup` 在首次安装时创建为平台模板，此后归用户所有。

### 接口与权限

- 平台路由保持现有路径，只对平台管理员开放；删除面向所有已登录用户的 `inspection-report-authenticated`。
- 租户路由：同一组接口挂在 `/kapis/{group}/v1alpha1/tenants/{tenant}/services/cluster-inspection/` 下。Nexus 只对带 `services/{service}` 段的路径按租户范围鉴权。`GET templates` 返回三层合并的列表并标出范围；`templates/{name}` 的增删改只作用于本租户模板。
- 请求体与 `PUT default-template` 以 `{scope: builtin|platform|tenant, name}` 指定模板；请求体没有版本字段，直接替换，不兼容旧格式。`ReportDocument.template` 增加 `scope`，属于新增字段，文档版本不变；PDF 渲染服务把缺少 `scope` 的文档读作 `platform`。
- 租户路由不校验记录所属租户：巡检任务没有租户标签（Nexus 按 fleet 代理到 KubeSphere 读取记录并由其鉴权），请求体又由调用方构造，校验无从实施也没有效果。
- 租户权限按查看与管理分为两个 RoleTemplate（`service-ref: cluster-inspection`、`scope: cluster`）：`cluster-inspection-report-view` 包含生成与导出报告、预览与数据上下文、读租户与平台模板；`cluster-inspection-report-manage` 包含增删改租户模板、设置与取消租户默认。它们不单独授予，由集群巡检 Chart 的 BuiltinRole 以 `aggregationRoleTemplates.templateNames` 聚合：`cluster-inspection-viewer` 聚合查看，`cluster-inspection-admin` 聚合两者。没有这两个角色的成员无权访问租户路由。
- 平台路由与租户路由都有 `DELETE default-template`，取消本路由的指针，落到下一级默认模板。

### 交付

1. 拆出 PDF 渲染服务，对外行为不变（本仓库已完成；清单见 `deploy/report-pdf/`）；Nexus Chart 加入 PDF 渲染服务（未完成）。
2. 模板存储改为 CRD，默认模板改为指针，记录创建者与修改者（本仓库已完成；Chart 的 `crds/` 与以 `lookup` 创建 `customized` 随第 3 步拆分 Chart 时完成）。
3. 租户路由、租户模板与 `{scope, name}` 引用（本仓库已完成；`deploy/` 改为集群巡检的参照清单）；services-museum 拆出 `platform-inspection` 与 `cluster-inspection` 两个 Chart（未完成）。
