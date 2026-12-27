use crate::{GPUJob, health};
use k8s_openapi::api::core::v1::Node;
use kube::ResourceExt;

const PHASES: [&str; 5] = ["Waiting", "Starting", "Running", "Done", "Failed"];

/// Turns the cluster into lines that Prometheus can read.
pub fn text(nodes: &[Node], jobs: &[GPUJob]) -> String {
    let mut out = String::from("# TYPE gpujob_gpus gauge\n");
    for n in nodes {
        let total = health::capacity(n);
        if total == 0 {
            continue; // no GPU node
        }
        // An empty reason means: these GPUs can be used.
        let reason = health::problem(n, false).unwrap_or_default();
        out += &format!("gpujob_gpus{{node={:?},reason={reason:?}}} {total}\n", n.name_any());
    }
    out += "# TYPE gpujob_jobs gauge\n";
    for phase in PHASES {
        let is = |j: &&GPUJob| j.status.as_ref().is_some_and(|s| s.phase == phase);
        let count = jobs.iter().filter(is).count();
        out += &format!("gpujob_jobs{{phase={phase:?}}} {count}\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn a_broken_node_shows_its_reason() {
        let node: Node = serde_json::from_value(json!({
            "metadata": { "name": "gpu-1" },
            "status": {
                "capacity": { "nvidia.com/gpu": "8" },
                "conditions": [{ "type": "GpuError", "status": "True", "reason": "Xid79" }]
            }
        }))
        .unwrap();
        let line = "gpujob_gpus{node=\"gpu-1\",reason=\"GPU error Xid79\"} 8";
        assert!(text(&[node], &[]).contains(line));
    }
}
