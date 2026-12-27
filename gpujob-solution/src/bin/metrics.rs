use axum::{Router, extract::State, http::StatusCode, routing::get};
use gpujob::{GPUJob, metrics};
use k8s_openapi::api::core::v1::Node;
use kube::{Api, Client, api::ListParams};

// Counts again each time Prometheus asks, so the numbers are never old.
async fn show(State(client): State<Client>) -> Result<String, (StatusCode, String)> {
    let failed = |e: kube::Error| (StatusCode::INTERNAL_SERVER_ERROR, e.to_string());
    let all = ListParams::default();
    let nodes = Api::<Node>::all(client.clone()).list(&all).await.map_err(failed)?;
    let jobs = Api::<GPUJob>::all(client).list(&all).await.map_err(failed)?;
    Ok(metrics::text(&nodes.items, &jobs.items))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = Client::try_default().await?;
    let app = Router::new().route("/metrics", get(show)).with_state(client);
    let port = tokio::net::TcpListener::bind("0.0.0.0:9100").await?;
    println!("numbers at http://localhost:9100/metrics");
    axum::serve(port, app).await?;
    Ok(())
}
