use gpujob::health;
use k8s_openapi::api::core::v1::Node;
use kube::{Api, Client, ResourceExt, api::ListParams};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let nodes: Api<Node> = Api::all(Client::try_default().await?);
    println!("{:<24}{:<7}{:<6}HEALTH", "NODE", "TYPE", "GPUS");
    for n in nodes.list(&ListParams::default()).await? {
        let kind = n.labels().get("gpu").cloned().unwrap_or("-".into());
        let health = health::problem(&n, false).unwrap_or("ok".into());
        println!("{:<24}{kind:<7}{:<6}{health}", n.name_any(), health::gpus(&n));
    }
    Ok(())
}
