---
status: accepted
date: 2026-12-04
---

# 拆分为 PDF 渲染服务与报告模板服务，以报告文档为边界

平台巡检与集群巡检是两个 Nexus 服务，可能同时安装，都需要报告能力。Nexus 以服务名为 release 名、各自 `helm upgrade --install`（不带 `--take-ownership`），同一对象不能由两个 release 渲染；同一 `group/version` 只能注册一个 `APIService`；Nexus 没有服务依赖。我们把报告服务拆成两部分：随 Nexus 部署一份、只接收报告文档并输出 PDF 的 **PDF 渲染服务**；两个巡检服务各带一份的**报告模板服务**（同一镜像，各用自己的 API group 和命名空间，各管各的模板），导出时在集群内调用 PDF 渲染服务。重的部分（Typst 与字体）只部署一份，模板随所属服务的生命周期安装、升级与卸载。

## 考虑过的方案

- **两个巡检 Chart 都渲染同一个 Deployment，用 `lookup` 先到先得并加 `helm.sh/resource-policy: keep`**：只有创建者的 release 会升级它；创建者卸载后对象残留，另一个 release 因归属注解冲突无法接管；两个都卸载后仍残留。
- **报告服务作为独立的 Nexus 服务**：归属清晰，但会在服务目录多出一项，需要管理员另行启动；要做到"内置"须先给 Nexus 加服务依赖。
- **整个报告服务放进 Nexus 核心 Chart**：未安装巡检时也在运行并暴露接口和入口，模板与巡检的生命周期脱钩。
- **PDF 渲染服务直接接收 Typst 源文件**：等于在 Nexus 核心组件里执行调用方提交的任意 Typst 程序。Typst 编译同步执行、没有超时和执行预算、无法中途取消，一个死循环就能占住编译线程；报告文本也不再保证以字符串字面量进入源文件。版式还会分散到各调用方。报告文档已是带 JSON Schema 的契约，页面也按它渲染，是自然的边界。

## 后果

- 报告文档的契约跨越 Nexus 与巡检服务两条发布线：PDF 渲染服务同时接受当前与上一个 `schemaVersion`，破坏性变更先升 PDF 渲染服务。
- PDF 渲染服务不注册 `APIService`，只在集群内暴露；NetworkPolicy 只放行报告模板服务的 Pod，并限制并发编译数。不可用时导出返回 503，页面报告不受影响。
- 本仓库改为 Cargo workspace：`report-document`（契约与 Schema）、`report-pdf`、`report-template`，构建两个镜像，报告模板服务的镜像不带 Typst 与字体。
