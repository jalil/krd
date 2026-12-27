use gpujob::health::{Verdict, classify, parse_xid};
use k8s_openapi::api::core::v1::Node;
use kube::{Api, Client, api::{Patch, PatchParams}};
use serde_json::json;
use tokio::io::{AsyncBufReadExt, BufReader};

// Reads kernel log lines and writes GPU errors onto this node.
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let me = std::env::var("NODE_NAME")?;
    let nodes: Api<Node> = Api::all(Client::try_default().await?);
    let mut lines = BufReader::new(tokio::io::stdin()).lines();

    while let Some(line) = lines.next_line().await? {
        let Some(xid) = parse_xid(&line) else { continue };
        let condition = match classify(xid) {
            Verdict::Error => "GpuError",
            Verdict::Warning => "GpuWarning",
            Verdict::Program => {
                println!("{me}: Xid {xid} looks like a program bug, node is fine");
                continue;
            }
        };
        let now = k8s_openapi::jiff::Timestamp::now().to_string();
        let change = json!({ "status": { "conditions": [{
            "type": condition,
            "status": "True",
            "reason": format!("Xid{xid}"),
            "message": line,
            "lastTransitionTime": now
        }]}});
        // Strategic: adds our condition and leaves the others alone.
        nodes.patch_status(&me, &PatchParams::default(), &Patch::Strategic(change)).await?;
        println!("{me}: Xid {xid} reported as {condition}");
    }
    Ok(())
}
