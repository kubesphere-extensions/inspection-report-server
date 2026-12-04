//! The Kubernetes client that watches template ConfigMaps speaks TLS, and
//! rustls panics at the first connection setup unless exactly one crypto
//! provider is compiled in. Dependency feature changes can drop it silently.

#[tokio::test]
async fn builds_a_tls_kubernetes_client() {
    let config = kube::Config::new("https://127.0.0.1:6443".parse().unwrap());
    kube::Client::try_from(config).expect("a client with a TLS connector");
}
