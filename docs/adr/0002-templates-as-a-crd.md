---
status: accepted
date: 2026-12-04
---

# 报告模板存为 CRD，CRD 放在两个巡检 Chart 的 `crds/` 目录

集群巡检要支持租户模板：租户内隔离，可设租户默认模板，且租户默认可以指向平台模板。我们把平台模板和租户模板都存为报告模板服务所在命名空间中的 `ReportTemplate`，两种默认模板改为单独的指针对象 `ReportTemplateDefault`，不再用 ConfigMap 加标签。对象名按范围确定（`platform.<name>`、`tenant.<tenant>.<name>`；指针为 `platform`、`tenant.<tenant>`），由 apiserver 保证（范围，名称）唯一；租户的对象带指向 `Tenant` 的 ownerReference，随租户删除。

## 考虑过的方案

- **继续用 ConfigMap**：RBAC 不能按标签收窄，服务账号须有整个命名空间 ConfigMap 的写权限；没有地方记录加载状态；"租户默认指向平台模板"无法用模板上的标签表达，仍需额外的指针对象。
- **为解决内存占用而换 CRD**：不成立。单个模板上限 1 MiB 与对象大小上限相当，内存取决于是否全部 watch，与存储类型无关；内存由每租户模板数上限（默认 50）控制。

## 后果

- CRD 是集群级对象，两个巡检 Chart 都要带它。放在 `crds/` 目录时 Helm 只在不存在时创建，不归属于任何 release，因此不冲突；代价是 Helm 永远不升级、不删除它，CRD 的 schema 要保持宽松，模板正文的结构校验留在报告模板服务。
- 不从 ConfigMap 迁移：没有生产环境在用。`generic` 仍编进镜像；`customized` 由集群巡检 Chart 用 `lookup` 在首次安装时创建为平台模板，此后归用户所有，升级不覆盖。
