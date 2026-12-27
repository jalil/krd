use futures::StreamExt;
use gpujob::{GPUJob, GPUJobStatus, plan::{Step, decide, goes_first, node_of, phase}};
use k8s_openapi::api::core::v1::{Node, Pod, Service};
use kube::{Api, Client, Error, Resource, ResourceExt};
use kube::api::{DeleteParams, ListParams, Patch, PatchParams, PostParams};
use kube::runtime::controller::{Action, Config, Controller};
use kube::runtime::{reflector::ObjectRef, watcher};
use serde_json::json;
use std::{sync::Arc, time::Duration};

/// Runs on the node, before the program.
const GPU_TEST: &str = include_str!("../gpu_test.sh");

async fn reconcile(job: Arc<GPUJob>, client: Arc<Client>) -> Result<Action, Error> {
    let name = job.name_any();
    let ns = job.namespace().unwrap();
    let c = (*client).clone();
    let jobs: Api<GPUJob> = Api::namespaced(c.clone(), &ns);
    let pods: Api<Pod> = Api::namespaced(c.clone(), &ns);

    // Ask the server, not the cache: placement needs the newest state.
    let Some(job) = jobs.get_opt(&name).await? else {
        return Ok(Action::await_change()); // deleted in the meantime
    };
    let old = job.status.clone().unwrap_or_default();
    if old.phase == "Done" || old.phase == "Failed" {
        return Ok(Action::await_change());
    }

    // LOOK
    let everything = ListParams::default();
    let nodes = Api::<Node>::all(c.clone()).list(&everything).await?.items;
    let all = Api::<Pod>::all(c.clone()).list(&everything).await?.items;
    let all_jobs = Api::<GPUJob>::all(c.clone()).list(&everything).await?.items;
    let label = format!("gpujob={name}");
    let mine = pods.list(&ListParams::default().labels(&label)).await?.items;

    // Old Pods are still shutting down: wait until they are gone.
    if mine.iter().any(|p| p.metadata.deletion_timestamp.is_some()) {
        return Ok(Action::requeue(Duration::from_secs(2)));
    }

    // DECIDE
    let step = match goes_first(&job, &all_jobs) {
        Some(other) if mine.is_empty() => {
            Step::Wait(format!("{} goes first", other.name_any()))
        }
        _ => decide(&job.spec, &old, &nodes, &mine, &all),
    };
    let mut new = old.clone();
    let mut again = Action::await_change();

    // ACT
    match step {
        Step::Wait(why) => {
            (new.phase, new.message) = ("Waiting".into(), why);
            new.nodes = vec![];
            again = Action::requeue(Duration::from_secs(30));
        }
        Step::Start(on) => {
            make_service(&job, &c, &ns).await?;
            for (rank, node) in on.iter().enumerate() {
                let pod = pod_for(&job, old.attempt, rank, node);
                pods.create(&PostParams::default(), &pod).await?;
            }
            new.phase = "Starting".into();
            new.message = format!("placed on {}", on.join(", "));
            new.nodes = on;
        }
        Step::StartAgain { why, program_failed } => {
            // Delete first, count second. A crash in between is safe: the next
            // round finds no Pods and simply starts the job again.
            remove(&pods, &mine).await?;
            new.attempt += 1;
            new.failures += program_failed as u32;
            (new.phase, new.message) = ("Waiting".into(), why);
            new.nodes = vec![];
            again = Action::requeue(Duration::from_secs(1));
        }
        Step::MarkNode(node) => {
            // Mark first, delete second. The other way round, a crash in
            // between would lose what the test found.
            mark(&c, &node).await?;
            remove(&pods, &mine).await?;
            new.attempt += 1;
            new.phase = "Waiting".into();
            new.message = format!("{node}: the GPU test found a sick GPU");
            new.nodes = vec![];
            again = Action::requeue(Duration::from_secs(1));
        }
        Step::Report { phase: now, message } => {
            if now == "Failed" {
                // Stop the Pods that still run, or they hold their GPUs forever.
                // The failed Pod stays, so the user can read its logs.
                let running: Vec<Pod> = mine.iter()
                    .filter(|p| !matches!(phase(p), "Succeeded" | "Failed"))
                    .cloned().collect();
                remove(&pods, &running).await?;
            }
            (new.phase, new.message) = (now.into(), message);
            new.nodes = mine.iter().filter_map(node_of).collect();
        }
    }
    save(&jobs, &name, &old, &new).await?;
    Ok(again)
}

/// Tell everybody that this node is doubtful, not only our own job.
async fn mark(c: &Client, node: &str) -> Result<(), Error> {
    let change = json!({ "status": { "conditions": [{
        "type": "GpuWarning",
        "status": "True",
        "reason": "TestFailed",
        "message": "the GPU test of a GPUJob found a sick GPU",
        "lastTransitionTime": k8s_openapi::jiff::Timestamp::now().to_string()
    }]}});
    let nodes: Api<Node> = Api::all(c.clone());
    nodes.patch_status(node, &PatchParams::default(), &Patch::Strategic(change)).await?;
    Ok(())
}

async fn remove(pods: &Api<Pod>, which: &[Pod]) -> Result<(), Error> {
    for p in which {
        match pods.delete(&p.name_any(), &DeleteParams::default()).await {
            Err(Error::Api(e)) if e.code == 404 => {} // already gone, fine
            other => { other?; }
        }
    }
    Ok(())
}

/// Write the status, but only if something changed.
async fn save(
    jobs: &Api<GPUJob>, name: &str, old: &GPUJobStatus, new: &GPUJobStatus,
) -> Result<(), Error> {
    if old != new {
        println!("{name}: {} ({})", new.phase, new.message);
        let change = json!({ "status": new });
        jobs.patch_status(name, &PatchParams::default(), &Patch::Merge(&change)).await?;
    }
    Ok(())
}

/// Gives every Pod a name that the others can find, such as train-0-0.train
async fn make_service(job: &GPUJob, c: &Client, ns: &str) -> Result<(), Error> {
    let name = job.name_any();
    let svc: Service = serde_json::from_value(json!({
        "apiVersion": "v1", "kind": "Service",
        "metadata": {
            "name": name,
            "ownerReferences": [job.controller_owner_ref(&()).unwrap()]
        },
        "spec": {
            "clusterIP": "None",
            "selector": { "gpujob": name },
            "publishNotReadyAddresses": true
        }
    })).unwrap();
    let api: Api<Service> = Api::namespaced(c.clone(), ns);
    api.patch(&name, &PatchParams::apply("gpujob").force(), &Patch::Apply(&svc)).await?;
    Ok(())
}

fn pod_for(job: &GPUJob, attempt: u32, rank: usize, node: &str) -> Pod {
    let name = job.name_any();
    let me = format!("{name}-{attempt}-{rank}");
    let gpus = job.spec.gpus_per_node.to_string();
    let mut pod = json!({
        "metadata": {
            "name": me,
            "labels": { "gpujob": name },
            "ownerReferences": [job.controller_owner_ref(&()).unwrap()]
        },
        "spec": {
            "hostname": me, "subdomain": name,
            "restartPolicy": "Never",
            "activeDeadlineSeconds": job.spec.time_limit_minutes.map(|m| m * 60),
            "nodeSelector": { "kubernetes.io/hostname": node },
            "tolerations": [{ "key": "nvidia.com/gpu", "operator": "Exists" }],
            "containers": [{
                "name": "job",
                "image": job.spec.image,
                "command": ["sh", "-c", job.spec.command],
                "env": [
                    { "name": "MASTER_ADDR", "value": format!("{name}-{attempt}-0.{name}") },
                    { "name": "MASTER_PORT", "value": "29500" },
                    { "name": "NODE_RANK", "value": rank.to_string() },
                    { "name": "NODE_COUNT", "value": job.spec.nodes.to_string() },
                    { "name": "GPUS_PER_NODE", "value": gpus }
                ],
                "resources": {
                    "limits": { "nvidia.com/gpu": gpus }
                }
            }]
        }
    });
    if let Some(claim) = &job.spec.checkpoint_claim {
        let spec = &mut pod["spec"];
        spec["volumes"] = json!([{
            "name": "save",
            "persistentVolumeClaim": { "claimName": claim }
        }]);
        let program = &mut spec["containers"][0];
        program["volumeMounts"] = json!([{ "name": "save", "mountPath": "/checkpoints" }]);
        let folder = format!("/checkpoints/{name}");
        let env = program["env"].as_array_mut().unwrap();
        env.push(json!({ "name": "CHECKPOINT_DIR", "value": folder }));
    }
    if job.spec.test_gpus {
        // An init container runs to its end before the program starts.
        pod["spec"]["initContainers"] = json!([{
            "name": "gpu-test",
            "image": job.spec.image,
            "command": ["sh", "-c", GPU_TEST],
            "env": [{ "name": "WANT", "value": gpus }],
            "resources": { "limits": { "nvidia.com/gpu": gpus } }
        }]);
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
    let any = watcher::Config::default();
    let controller = Controller::new(Api::<GPUJob>::all(client.clone()), any.clone());
    let known_jobs = controller.store();
    println!("controller started");
    controller
        .owns(Api::<Pod>::all(client.clone()), any.clone())
        // A node changed? Then every job should look again.
        .watches(Api::<Node>::all(client.clone()), any, move |_node| {
            let jobs = known_jobs.state().into_iter();
            jobs.map(|j| ObjectRef::from_obj(&*j)).collect::<Vec<_>>()
        })
        // One job at a time, so two jobs never take the same GPUs.
        .with_config(Config::default().concurrency(1))
        .shutdown_on_signal()
        .run(reconcile, on_error, Arc::new(client))
        .for_each(|_| async {})
        .await;
    Ok(())
}
