use futures::StreamExt;
use gpujob::{GPUJob, health};
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::{Api, Client, Error, Resource, ResourceExt};
use kube::api::{ListParams, Patch, PatchParams, PostParams};
use kube::runtime::{Controller, controller::Action, watcher};
use serde_json::json;
use std::{sync::Arc, time::Duration};

async fn reconcile(job: Arc<GPUJob>, client: Arc<Client>) -> Result<Action, Error> {
    let name = job.name_any();
    let ns = job.namespace().unwrap();
    let jobs: Api<GPUJob> = Api::namespaced((*client).clone(), &ns);
    let pods: Api<Pod> = Api::namespaced((*client).clone(), &ns);
    let nodes: Api<Node> = Api::all((*client).clone());

    // 1. Finished jobs stay finished.
    let old = job.status.clone().unwrap_or_default();
    if old.phase == "Done" || old.phase == "Failed" {
        return Ok(Action::await_change());
    }

    // 2. What is true right now?
    let (phase, message) = match pods.get_opt(&name).await? {
        Some(pod) => {
            let node = pod.spec.and_then(|s| s.node_name);
            let message = node.map(|n| format!("on {n}")).unwrap_or("no node yet".into());
            let phase = match pod.status.and_then(|s| s.phase).as_deref() {
                Some("Succeeded") => "Done",
                Some("Failed") => "Failed",
                Some("Running") => "Running",
                _ => "Starting",
            };
            (phase, message)
        }
        None => {
            // 3. THE RULE: collect every node with a GPU error...
            let bad: Vec<String> = nodes.list(&ListParams::default()).await?.iter()
                .filter(|n| health::problem(n, job.spec.allow_warnings).is_some())
                .map(|n| n.name_any())
                .collect();
            println!("{name}: avoiding {bad:?}");
            // ...and create a Pod that may not go there.
            pods.create(&PostParams::default(), &pod_for(&job, &bad)).await?;
            ("Starting", format!("avoiding {} bad nodes", bad.len()))
        }
    };

    // 4. Report, but only if something changed.
    if phase != old.phase || message != old.message {
        let status = json!({ "status": { "phase": phase, "message": message } });
        jobs.patch_status(&name, &PatchParams::default(), &Patch::Merge(&status)).await?;
    }
    Ok(Action::await_change())
}

fn pod_for(job: &GPUJob, bad: &[String]) -> Pod {
    let mut rules = vec![];
    if !bad.is_empty() {
        rules.push(json!({
            "key": "kubernetes.io/hostname", "operator": "NotIn", "values": bad }));
    }
    if let Some(t) = &job.spec.gpu_type {
        rules.push(json!({ "key": "gpu", "operator": "In", "values": [t] }));
    }
    let mut pod = json!({
        "metadata": {
            "name": job.name_any(),
            "ownerReferences": [job.controller_owner_ref(&()).unwrap()]
        },
        "spec": {
            "restartPolicy": "Never",
            "tolerations": [{ "key": "nvidia.com/gpu", "operator": "Exists" }],
            "containers": [{
                "name": "job",
                "image": job.spec.image,
                "command": ["sh", "-c", job.spec.command],
                "resources": {
                    "limits": { "nvidia.com/gpu": job.spec.gpus_per_node.to_string() }
                }
            }]
        }
    });
    if !rules.is_empty() {
        pod["spec"]["affinity"] = json!({ "nodeAffinity": {
            "requiredDuringSchedulingIgnoredDuringExecution": {
                "nodeSelectorTerms": [{ "matchExpressions": rules }] }}});
    }
    serde_json::from_value(pod).unwrap()
}

fn on_error(_: Arc<GPUJob>, err: &Error, _: Arc<Client>) -> Action {
    eprintln!("error: {err}");
    Action::requeue(Duration::from_secs(5))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let client = Client::try_default().await?;
    let jobs: Api<GPUJob> = Api::all(client.clone());
    let pods: Api<Pod> = Api::all(client.clone());
    println!("simple controller started");
    Controller::new(jobs, watcher::Config::default())
        .owns(pods, watcher::Config::default())
        .shutdown_on_signal()
        .run(reconcile, on_error, Arc::new(client))
        .for_each(|_| async {})
        .await;
    Ok(())
}
