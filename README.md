# inspection-report-server

KubeSphere Nexus 巡检服务的报告服务：按可配置的报告模板，把 KubeEye 巡检结果生成为巡检报告（页面使用的 `ReportDocument` 与 PDF）。修改报告内容只需更新模板配置，不改代码、不重新部署。

本服务取代 KubeEye 扩展组件中的 `kube-eye-export-server` 在 Nexus 中的用途；旧服务冻结，KSE 中的 KubeEye 扩展继续使用旧镜像。

- 设计：[docs/design.md](docs/design.md)
- 模板配置教程：[docs/template-tutorial.md](docs/template-tutorial.md)
- 编写模板（速查）：[docs/templates.md](docs/templates.md)
- 契约：[schemas/](schemas/)（`ReportDocument`、报告模板、数据上下文的 JSON Schema）

状态：第一期已实现并以 `APIService` 注册到 Nexus；第二期的模板写接口与默认模板接口已实现；控制台尚未改为提交记录数据。见设计文档的[验证](docs/design.md#验证)与[待确认](docs/design.md#待确认)。

## 开发

```bash
cargo test
cargo clippy --all-targets -- -D warnings
cargo fmt --all
```

契约类型变化后重新生成 JSON Schema：

```bash
UPDATE_SCHEMAS=1 cargo test schemas_are_current
```

本地运行时不连接 Kubernetes，从目录读取自定义模板。内置的 `generic` 始终可用；需要 `customized` 时读取 `deploy/templates`，读取示例模板时用 `examples/templates`：

```bash
cp examples/config.yaml config.yaml
APP_TEMPLATES__DIR=./deploy/templates cargo run
```

配置项见 [examples/config.yaml](examples/config.yaml)，每项都可用 `APP_` 前缀的环境变量覆盖（`__` 表示层级）。

## 接口

报告服务保持独立，不调用 Nexus 巡检 API 或其他服务：控制台从 Nexus 巡检 API 读取记录（`task`）、巡检任务（`plan`，可选）与 `type=json` 的逐集群结果（`results`），原样以 JSON 请求体提交。报告服务负责模板、渲染与 PDF，不做认证与授权，由 Nexus 负责。

接口挂在 `server.base_path` 下，默认 `/kapis/inspection-report.nexus.kubesphere.io/v1alpha1`，与注册到 Nexus 的 `APIService` 的 group/version 一致（Nexus 原样转发 `/kapis/{group}/{version}/...` 路径）。下表省略该前缀。请求体的 JSON Schema 见 [schemas/](schemas/)。

| 接口                          | 请求体                                                    | 用途                                       |
| ----------------------------- | --------------------------------------------------------- | ------------------------------------------ |
| `POST /reports`               | `{ task, plan?, results, scope?, lang?, tz?, template? }` | 报告文档 `ReportDocument`                  |
| `POST /reports/export`        | 同上，另加 `name`                                         | 以 `name` 为标题的 PDF                     |
| `POST /contexts`              | `{ task, plan?, results, scope?, lang?, tz? }`            | 数据上下文                                 |
| `POST /previews`              | 同 `/contexts`，另加 `source`（模板 YAML）                | 用未保存的模板试算                         |
| `GET /templates`              | -                                                         | 模板列表与状态                             |
| `GET /templates/{name}`       | -                                                         | 模板内容                                   |
| `POST /templates`             | `{ name, source }`                                        | 校验后新建自定义模板，返回 201 与模板内容  |
| `PUT /templates/{name}`       | `{ source, version? }`                                    | 校验后更新自定义模板，返回 200 与模板内容  |
| `DELETE /templates/{name}`    | -                                                         | 删除自定义模板，返回 204                   |
| `PUT /default-template`       | `{ name }`                                                | 设置平台默认模板，返回 204                 |
| `GET /healthz`、`GET /readyz` | -                                                         | 存活与就绪（模板加载完成后就绪），不带前缀 |

`template` 未指定时使用平台默认模板，指定的模板不存在时返回 404。请求体默认不超过 32 MiB（`server.max_body_bytes`）。

模板写接口把模板写入带模板标签的 ConfigMap，返回 201、200、204 时已生效；报告服务的 watch 5 秒内未同步到本次写入时返回 202：写入已保存但尚未生效，随后的报告请求可能仍使用旧模板（或对新建的模板返回 404），同步后生效。内置模板不可修改或删除（409），模板不合法时返回 400 与 `issues`。`PUT /default-template` 把默认模板标签移到指定模板上，其他模板去掉该标签；指定 `generic` 时去掉所有该标签，回退到内置模板；指定的模板不存在或无法加载时返回 404。以 `templates.dir` 读取模板或关闭 watch 时没有可写的存储，写接口返回 409。

## 部署

[deploy/](deploy/) 是 kustomize 清单，部署到巡检服务的命名空间 `service-inspection`：

| 文件                              | 内容                                                                                                                                                                                      |
| --------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `rbac.yaml`                       | ServiceAccount 与 Role，读写本命名空间的 ConfigMap（自定义模板）                                                                                                                          |
| `service.yaml`、`deployment.yaml` | ClusterIP Service 与 Deployment                                                                                                                                                           |
| `networkpolicy.yaml`              | 只允许 Nexus（`kubesphere-nexus-system` 命名空间中 `app: ks-nexus-apiserver` 的 Pod）访问 8080 端口                                                                                       |
| `apiservice.yaml`                 | 注册到 Nexus 的 `APIService`（group `inspection-report.nexus.kubesphere.io`、version `v1alpha1`）                                                                                         |
| `templates/`                      | 随部署下发的报告模板（目前是 `customized`），`kustomization.yaml` 为每份生成同名、带模板标签的 ConfigMap，各环境可在 overlay 中删除或替换，见[模板编写指南](docs/templates.md#随部署下发) |
| `entry.yaml`                      | 入口 `GlobalRole` 与 `GlobalRoleBinding`：所有已登录用户（`system:authenticated`）可调用 `POST /reports`、`POST /reports/export`，以及 `GET /templates`、`GET /templates/{name}`          |

镜像 tag 在 `kustomization.yaml` 的 `images` 中修改，默认 `main`。

```bash
kubectl apply -k deploy/
kubectl -n service-inspection rollout status deploy/inspection-report-server
```

Nexus 只在 `APIService` 的 `status.state` 为 `Available` 时转发。apply 不会设置这个状态，需要在服务就绪后置位；升级、重启或缩容后也要确认它仍然正确：

```bash
kubectl patch apiservice.service.nexus.kubesphere.io inspection-report \
  --subresource=status --type=merge -p '{"status":{"state":"Available"}}'
```

`previews`、`contexts`、模板写接口（`templates` 的 `create`、`update`、`delete`）与默认模板接口（`default-template` 的 `update`）不在入口规则内，只有 `global-admin` 这类拥有相应权限的角色可以访问。预览会渲染调用者提交的任意模板，应只开放给平台管理员。

## 部署要点

- 服务只以 ClusterIP 暴露，经 Nexus 转发访问。服务只提供 HTTP，而 `APIService` 的 `spec.service` 固定使用 HTTPS，所以用 `spec.url` 指向 `http://<service>.<namespace>.svc:8080`；改命名空间时要同步修改 `apiservice.yaml`。
- 服务不访问 Nexus 巡检 API，不需要配置其地址。服务账号在模板所在命名空间 `get`、`list`、`watch` ConfigMap，并以自身身份 `create`、`update`、`patch`、`delete` ConfigMap 来执行模板写接口与默认模板接口；Kubernetes RBAC 不能按标签授权，服务只改动带模板标签的 ConfigMap。谁能调用写接口由 Nexus 入口鉴权决定。
- 服务本身不鉴权，必须只让 Nexus 访问：`networkpolicy.yaml` 拒绝其他来源的入站流量，否则集群内任意工作负载都能绕过 Nexus 直接调用写接口，借用服务账号修改或删除模板。集群的 CNI 须支持 NetworkPolicy（如 Calico）；Nexus 的命名空间或 Pod 标签不同时要同步修改。kubelet 探针来自本节点，不受影响。
- 镜像 `hub.kubesphere.com.cn/kubesphere/inspection-report-server`，支持 amd64 与 arm64；推送 main 时发布 `main`、`sha-<short>`，推送 `v*` tag 时发布 `<version>`、`<major>.<minor>`、`latest`。
- 默认镜像基于 `gcr.io/distroless/cc-debian13:nonroot`，没有 shell；排查问题时改用同版本加 `-debug` 后缀的镜像（如 `1.2.3-debug`），基于 `debian:trixie-slim`，二进制和字体相同。两者都以 UID 65532 运行。
- 镜像内置 `fonts-noto-cjk` 中的黑体（`Noto Sans CJK`，Regular 与 Bold）以渲染中文 PDF，报告全篇使用黑体；宋体（`Noto Serif CJK`）未使用，已从镜像中删除，见 [Dockerfile](Dockerfile)。
- `fonts.dirs`（默认 `/usr/share/fonts`）下的字体以 mmap 方式加载，目录须只读：映射期间原地修改字体文件（截断或覆写内容）属于未定义行为，可能导致进程崩溃或读到被改动的字体数据；整体替换或删除文件不受影响。
