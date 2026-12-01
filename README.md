# inspection-report-server

KubeSphere Nexus 巡检服务的报告服务：按可配置的报告模板，把 KubeEye 巡检结果生成为巡检报告（页面使用的 `ReportDocument` 与 PDF）。修改报告内容只需更新模板配置，不改代码、不重新部署。

状态：设计已确认，未实现。设计见 [docs/design.md](docs/design.md)。

本服务取代 KubeEye 扩展组件中的 `kube-eye-export-server` 在 Nexus 中的用途；旧服务冻结，KSE 中的 KubeEye 扩展继续使用旧镜像。
