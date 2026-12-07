# inspection-report-server

KubeSphere Nexus 巡检服务的报告服务：按可配置的报告模板，把 KubeEye 巡检结果生成为巡检报告（页面使用的 `ReportDocument` 与 PDF）。修改报告内容只需更新模板配置，不改代码、不重新部署。

本仓库构建两个服务（术语见 [CONTEXT.md](CONTEXT.md)，拆分的理由见 [ADR 0001](docs/adr/0001-split-at-the-report-document.md)）：

- **报告模板服务**（`crates/report-template`，镜像 `inspection-report-server`）：管理报告模板，按巡检记录生成报告文档；随巡检服务部署。
- **PDF 渲染服务**（`crates/report-pdf`，镜像 `report-pdf`）：把报告文档渲染成 PDF；随 Nexus 部署一份，导出时由报告模板服务在集群内调用。

两者共用的契约在 `crates/report-document`。

本服务取代 KubeEye 扩展组件中的 `kube-eye-export-server` 在 Nexus 中的用途；旧服务冻结，KSE 中的 KubeEye 扩展继续使用旧镜像。

- 设计：[docs/design.md](docs/design.md)
- 模板配置教程：[docs/template-tutorial.md](docs/template-tutorial.md)
- 编写模板（速查）：[docs/templates.md](docs/templates.md)
- 契约：[schemas/](schemas/)（`ReportDocument`、报告模板、数据上下文的 JSON Schema）

状态：第一期已实现并以 `APIService` 注册到 Nexus；第二期的模板写接口与默认模板接口已实现；控制台尚未改为提交记录数据。见设计文档的[验证](docs/design.md#验证)与[待确认](docs/design.md#待确认)。

## 开发

```bash
cargo test --workspace
cargo clippy --workspace --all-targets -- -D warnings
cargo fmt --all
```

契约类型变化后重新生成 JSON Schema：

```bash
UPDATE_SCHEMAS=1 cargo test schemas_are_current
```

本地运行时不连接 Kubernetes，从目录读取自定义模板。内置的 `generic` 始终可用；需要 `customized` 时读取 `deploy/templates`，读取示例模板时用 `examples/templates`。导出 PDF 需要同时运行 PDF 渲染服务，这里让它监听 8081：

```bash
APP_SERVER__PORT=8081 cargo run --bin report-pdf
```

```bash
APP_TEMPLATES__DIR=./deploy/templates APP_PDF__URL=http://127.0.0.1:8081 cargo run --bin inspection-report-server
```

配置项见 [examples/config.yaml](examples/config.yaml)（报告模板服务）与 [examples/report-pdf-config.yaml](examples/report-pdf-config.yaml)（PDF 渲染服务），每项都可用 `APP_` 前缀的环境变量覆盖（`__` 表示层级）。

## 接口

报告模板服务不调用 Nexus 巡检 API：控制台从 Nexus 巡检 API 读取记录（`task`）、巡检任务（`plan`，可选）与 `type=json` 的逐集群结果（`results`），原样以 JSON 请求体提交。报告模板服务负责模板与渲染，导出时把报告文档交给 PDF 渲染服务；两者都不做认证与授权，由 Nexus 负责。

接口挂在 `server.base_path` 下，与注册到 Nexus 的 `APIService` 的 group/version 一致（Nexus 原样转发 `/kapis/{group}/{version}/...` 路径）：平台巡检默认 `/kapis/platform-inspection-report.nexus.kubesphere.io/v1alpha1`，集群巡检为 `/kapis/cluster-inspection-report.nexus.kubesphere.io/v1alpha1`。这是平台路由，只对平台管理员开放。集群巡检打开租户模板（`tenant_templates.enabled`）后，同一组接口还挂在租户路由 `{base_path}/tenants/{tenant}/services/cluster-inspection` 下，由 Nexus 按租户角色鉴权。下表省略这些前缀。请求体的 JSON Schema 见 [schemas/](schemas/)。

| 接口                          | 请求体                                                    | 用途                                       |
| ----------------------------- | --------------------------------------------------------- | ------------------------------------------ |
| `POST /reports`               | `{ task, plan?, results, scope?, lang?, tz?, template? }`，`template` 为 `{ scope, name }` | 报告文档 `ReportDocument`                  |
| `POST /reports/export`        | 同上，另加 `name`                                         | 以 `name` 为标题的 PDF；PDF 渲染服务不可用时 503 |
| `POST /contexts`              | `{ task, plan?, results, scope?, lang?, tz? }`            | 数据上下文                                 |
| `POST /previews`              | 同 `/contexts`，另加 `source`（模板 YAML）                | 用未保存的模板试算                         |
| `GET /templates`              | -                                                         | 模板列表与状态：内置、平台模板，租户路由另含本租户模板 |
| `GET /templates/{name}`       | -                                                         | 模板内容：平台路由读内置与平台模板，租户路由只读本租户模板 |
| `GET /platform-templates/{name}` | -                                                      | 仅租户路由：读内置或平台模板，如复制为租户模板 |
| `POST /templates`             | `{ name, source }`                                        | 校验后新建本路由的自定义模板，返回 201 与模板内容 |
| `PUT /templates/{name}`       | `{ source, version? }`                                    | 校验后更新本路由的自定义模板，返回 200 与模板内容 |
| `DELETE /templates/{name}`    | -                                                         | 删除本路由的自定义模板，返回 204           |
| `PUT /default-template`       | `{ scope, name }`                                         | 设置本路由的默认模板，返回 204             |
| `DELETE /default-template`    | -                                                         | 取消本路由的默认模板，返回 204             |
| `GET /healthz`、`GET /readyz` | -                                                         | 存活与就绪（模板加载完成后就绪），不带前缀 |

模板以 `{ scope, name }` 指定，`scope` 为 `builtin`、`platform` 或 `tenant`（本租户模板，只能在租户路由上指定，平台路由返回 400）；模板名只在同一 scope 内唯一。`template` 未指定时依次使用租户默认模板、平台默认模板与内置 `generic`，指定的模板不存在或无法加载时返回 404。报告文档的 `template` 带 `scope`。请求体默认不超过 32 MiB（`server.max_body_bytes`）。

租户路由只接受本租户的记录：巡检任务（`task`）的标签 `inspection.nexus.kubesphere.io/tenant` 须等于路径中的租户，否则返回 403；路径中的租户名不合法时返回 404。

模板写接口把平台模板写为 `ReportTemplate` 对象 `platform.<模板名>`，租户模板写为 `tenant.<租户>.<模板名>`，其 ownerReference 指向 Nexus 的 `Tenant`，删除租户时一并删除；租户不存在时返回 404，每个租户最多 `tenant_templates.max_per_tenant`（默认 50）个模板，超出时返回 409。写接口返回 201、200、204 时已生效；报告服务的 watch 5 秒内未同步到本次写入时返回 202：写入已保存但尚未生效，随后的报告请求可能仍使用旧模板（或对新建的模板返回 404），同步后生效。模板名为 1 至 63 个小写字母、数字或 `-`。内置模板不可修改或删除（409），模板不合法时返回 400 与 `issues`。新建与修改以 Nexus 转发的 `X-Remote-User` 记录创建者与最后修改者，模板列表与详情返回 `createdBy`、`updatedBy`。`PUT /default-template` 把本路由的默认模板指针（平台为 `ReportTemplateDefault/platform`，租户为 `tenant.<租户>`）指向指定模板；租户默认模板可以是本租户、平台或内置模板，平台默认模板不能指定 `tenant`（400）；指定的模板不存在或无法加载时返回 404。`DELETE /default-template` 删除本路由的指针。租户指针缺失或指向的模板被删除、无法加载时，报告回退到平台默认模板，平台的再回退到 `generic`；`GET /templates` 的 `defaultTemplate` 返回本路由的指针本身（未设置时为 null），条目的 `default` 标出实际生效的模板，条目带 `scope`。以 `templates.dir` 读取模板或关闭 watch 时没有可写的存储，写接口返回 409。

PDF 渲染服务只在集群内暴露，不注册 `APIService`：`POST /pdf` 接收 `{ name, document }`（[schemas/pdf-request.schema.json](schemas/pdf-request.schema.json)），返回 PDF；失败时返回 `{ code, message }`（[schemas/pdf-error.schema.json](schemas/pdf-error.schema.json)）。它先检查 `document.schemaVersion`，不认识的版本返回 422 与 `unsupportedVersion`，报告模板服务据此返回 503；纸张与 logo 按保存模板时的规则再检查一遍。同时编译的 PDF 数受 `render.max_concurrent` 限制，其余请求排队，报告模板服务最多等待 `pdf.timeout_seconds`（默认 60 秒）。

## 部署

### 报告模板服务

[deploy/](deploy/) 是集群巡检的 kustomize 清单，部署到其命名空间 `service-cluster-inspection`，打开租户模板；平台巡检的差异见表后：

| 文件                              | 内容                                                                                                                                                                                      |
| --------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `crds/`                           | CRD `ReportTemplate`（报告模板）与 `ReportTemplateDefault`（默认模板指针），由 `crates/report-template/src/template/crd.rs` 生成，勿手改                                                    |
| `rbac.yaml`                       | ServiceAccount 与 Role，读写本命名空间的 `reporttemplates` 与 `reporttemplatedefaults`；ClusterRole 只 `get` Nexus 的 `tenants`，以设置租户模板的 ownerReference |
| `service.yaml`、`deployment.yaml` | ClusterIP Service 与 Deployment；以 `APP_SERVER__BASE_PATH` 与 `APP_TENANT_TEMPLATES__ENABLED` 设置路径并打开租户路由；Pod 带 `report.nexus.kubesphere.io/pdf-client: "true"` 标签，以通过 PDF 渲染服务的 NetworkPolicy |
| `networkpolicy.yaml`              | 只允许 Nexus（`kubesphere-nexus-system` 命名空间中 `app: ks-nexus-apiserver` 的 Pod）访问 8080 端口                                                                                       |
| `apiservice.yaml`                 | 注册到 Nexus 的 `APIService` `cluster-inspection-report`（group `cluster-inspection-report.nexus.kubesphere.io`、version `v1alpha1`）                                                     |
| `templates.yaml`、`templates/`    | 随部署下发的平台模板（目前是 `customized`）：`templates.yaml` 是 `ReportTemplate` 对象，`kustomization.yaml` 把 `templates/` 中同名文件的内容填入其 `spec.source`，各环境可在 overlay 中删除或替换，见[模板编写指南](docs/templates.md#随部署下发) |
| `roletemplates.yaml`              | 租户路由的权限：`Category` 与 `RoleTemplate` `cluster-inspection-report-view`、`cluster-inspection-report-manage`，见[权限](#权限)                                                      |

镜像 tag 在 `kustomization.yaml` 的 `images` 中修改，默认 `main`。

平台巡检的部署与之相比：命名空间为 `service-platform-inspection`，`APIService` 为 `platform-inspection-report`（group `platform-inspection-report.nexus.kubesphere.io`，即 `server.base_path` 的默认值，不必设置 `APP_SERVER__BASE_PATH`），不设置 `APP_TENANT_TEMPLATES__ENABLED`，也不需要 ClusterRole 与 `roletemplates.yaml`。两个巡检服务的 Chart 各带一份，CRD 相同。

CRD 须先于使用它的对象建立，所以先单独 apply CRD：

```bash
kubectl apply -f deploy/crds/
```

```bash
kubectl apply -k deploy/
```

```bash
kubectl -n service-cluster-inspection rollout status deploy/inspection-report-server
```

Nexus 只在 `APIService` 的 `status.state` 为 `Available` 时转发。apply 不会设置这个状态，需要在服务就绪后置位；升级、重启或缩容后也要确认它仍然正确：

```bash
kubectl patch apiservice.service.nexus.kubesphere.io cluster-inspection-report \
  --subresource=status --type=merge -p '{"status":{"state":"Available"}}'
```

### PDF 渲染服务

[deploy/report-pdf/](deploy/report-pdf/) 部署到 Nexus 的命名空间 `kubesphere-nexus-system`，是 Nexus Helm Chart 中同名对象的参照：ClusterIP Service `report-pdf`（即报告模板服务 `pdf.url` 的默认值 `http://report-pdf.kubesphere-nexus-system.svc:8080`）、Deployment，以及只放行带 `report.nexus.kubesphere.io/pdf-client: "true"` 标签的 Pod 的 NetworkPolicy。

```bash
kubectl apply -k deploy/report-pdf/
```

### 权限

平台路由没有入口角色，只有 `global-admin` 这类拥有全部权限的角色可以访问。租户路由由 Nexus 按成员在该租户的角色鉴权，资源为服务后的第一段路径（`reports`、`contexts`、`previews`、`templates`、`platform-templates`、`default-template`），动词按方法与路径中有无对象名确定：`DELETE /default-template` 没有对象名，为 `deletecollection`。`roletemplates.yaml` 把租户路由的权限分成两个 RoleTemplate（`scope: cluster`）：

- `cluster-inspection-report-view`：生成与导出报告、预览与数据上下文，读取模板列表与平台模板，可以用租户或平台的模板导出。
- `cluster-inspection-report-manage`：增删改租户模板，设置与取消租户默认模板。

它们不单独授予，由集群巡检 Chart 的 BuiltinRole 在 `aggregationRoleTemplates.templateNames` 中按名称聚合：`cluster-inspection-viewer` 聚合前者，`cluster-inspection-admin` 聚合两者。租户成员只有被授予其中一个角色才能访问租户路由，两个都没有则无权访问。平台模板对租户只读。

权限约定：平台管理员可以访问平台巡检与集群巡检（平台路由与所有租户路由）；租户只能使用集群巡检。

## 部署要点

- 服务只以 ClusterIP 暴露，经 Nexus 转发访问。服务只提供 HTTP，而 `APIService` 的 `spec.service` 固定使用 HTTPS，所以用 `spec.url` 指向 `http://<service>.<namespace>.svc:8080`；改命名空间时要同步修改 `apiservice.yaml` 与 `rbac.yaml` 中 ClusterRoleBinding 的 subject。
- 服务不访问 Nexus 巡检 API，不需要配置其地址。服务账号在模板所在命名空间 `get`、`list`、`watch` `reporttemplates` 与 `reporttemplatedefaults`，并以自身身份写入它们来执行模板写接口与默认模板接口，不再需要 ConfigMap 权限。谁能调用写接口由 Nexus 鉴权决定；`X-Remote-User` 只用于记录创建者与修改者。
- CRD 是集群级对象。巡检 Chart 把它放在 `crds/` 目录：Helm 只在不存在时创建，不升级也不删除，所以 CRD 的 schema 保持宽松（保留未知字段），模板内容由报告模板服务校验，见 [ADR 0002](docs/adr/0002-templates-as-a-crd.md)。
- 服务本身不鉴权，必须只让 Nexus 访问：`networkpolicy.yaml` 拒绝其他来源的入站流量，否则集群内任意工作负载都能绕过 Nexus 直接调用写接口，借用服务账号修改或删除模板。集群的 CNI 须支持 NetworkPolicy（如 Calico）；Nexus 的命名空间或 Pod 标签不同时要同步修改。kubelet 探针来自本节点，不受影响。
- 镜像 `hub.kubesphere.com.cn/kubesphere/inspection-report-server`（报告模板服务）与 `hub.kubesphere.com.cn/kubesphere/report-pdf`（PDF 渲染服务）由同一个 [Dockerfile](Dockerfile) 构建，支持 amd64 与 arm64；推送 main 时发布 `main`、`sha-<short>`，推送 `v*` tag 时发布 `<version>`、`<major>.<minor>`、`latest`。
- 默认镜像基于 `gcr.io/distroless/cc-debian13:nonroot`，没有 shell；排查问题时改用同版本加 `-debug` 后缀的镜像（如 `1.2.3-debug`），基于 `debian:trixie-slim`，二进制（与字体）相同。都以 UID 65532 运行。
- 只有 PDF 渲染服务的镜像带字体：内置 `fonts-noto-cjk` 中的黑体（`Noto Sans CJK`，Regular 与 Bold）以渲染中文 PDF，报告全篇使用黑体；宋体（`Noto Serif CJK`）未使用，已从镜像中删除。报告模板服务的镜像不带 Typst 与字体。
- PDF 渲染服务 `fonts.dirs`（默认 `/usr/share/fonts`）下的字体以 mmap 方式加载，目录须只读：映射期间原地修改字体文件（截断或覆写内容）属于未定义行为，可能导致进程崩溃或读到被改动的字体数据；整体替换或删除文件不受影响。
