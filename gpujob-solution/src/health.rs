use k8s_openapi::api::core::v1::Node;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use std::collections::BTreeMap;

/// What an Xid tells us about the node.
#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Verdict {
    /// Broken hardware or driver. Keep jobs away.
    Error,
    /// Worth a look, but the node still works.
    Warning,
    /// Usually a bug in the program. The node is fine.
    Program,
}

pub fn classify(xid: u32) -> Verdict {
    match xid {
        48 | 64 | 95 => Verdict::Error, // GPU memory is damaged
        74 => Verdict::Error,           // the GPU-to-GPU link (NVLink) has errors
        79 => Verdict::Error,           // the GPU has fallen off the bus
        62 | 119 | 120 => Verdict::Error, // the GPU's own small computer is stuck
        13 | 31 | 43 | 45 => Verdict::Program,
        _ => Verdict::Warning, // for example 63, 92, 94, or one we don't know
    }
}

/// Finds the number in: NVRM: Xid (PCI:0000:5a:00): 79, GPU has fallen off the bus.
pub fn parse_xid(line: &str) -> Option<u32> {
    let (_, rest) = line.split_once("Xid (")?;
    let (_, rest) = rest.split_once("): ")?;
    let digits: String = rest.chars().take_while(|c| c.is_ascii_digit()).collect();
    digits.parse().ok()
}

/// The GPU number in a list like {cpu: 64, nvidia.com/gpu: 8}. 0 if there is none.
pub fn amount(list: Option<&BTreeMap<String, Quantity>>) -> i64 {
    let gpus = list.and_then(|l| l.get("nvidia.com/gpu"));
    gpus.and_then(|q| q.0.parse().ok()).unwrap_or(0)
}

/// How many GPUs jobs may use on this node.
pub fn gpus(node: &Node) -> i64 {
    amount(node.status.as_ref().and_then(|s| s.allocatable.as_ref()))
}

/// How many GPUs are built into this node, broken or not.
pub fn capacity(node: &Node) -> i64 {
    amount(node.status.as_ref().and_then(|s| s.capacity.as_ref()))
}

/// If the condition is on, returns the reason, for example "Xid79".
fn condition(node: &Node, name: &str) -> Option<String> {
    let all = node.status.as_ref()?.conditions.as_ref()?;
    let c = all.iter().find(|c| c.type_ == name && c.status == "True")?;
    Some(c.reason.clone().unwrap_or_default())
}

/// A real GPU error. Bad enough to move a job that is already running.
pub fn error(node: &Node) -> Option<String> {
    let ours = condition(node, "GpuError").map(|xid| format!("GPU error {xid}"));
    ours.or_else(|| nvsentinel(node))
}

/// A GPU fault that NVSentinel wrote on this node, such as SysLogsXIDError.
fn nvsentinel(node: &Node) -> Option<String> {
    let is_fault = |name: &str| {
        let theirs = name.starts_with("Gpu") || name.starts_with("SysLogs");
        // GpuDcgm... means: the checker can't reach the GPU tool. No proof of a broken GPU.
        theirs && !name.starts_with("GpuDcgm") && name != "GpuWarning"
    };
    let all = node.status.as_ref()?.conditions.as_ref()?;
    let bad = all.iter().find(|c| c.status == "True" && is_fault(&c.type_))?;
    Some(format!("NVSentinel found {}", bad.type_))
}

/// Any reason not to START a job here. None means the node is healthy.
pub fn problem(node: &Node, allow_warnings: bool) -> Option<String> {
    if let Some(why) = error(node) {
        return Some(why);
    }
    if let (false, Some(xid)) = (allow_warnings, condition(node, "GpuWarning")) {
        return Some(format!("GPU warning {xid}"));
    }
    if condition(node, "Ready").is_none() {
        return Some("node is not ready".into());
    }
    let total = capacity(node);
    if gpus(node) < total {
        return Some(format!("only {} of {total} GPUs work", gpus(node)));
    }
    if node.spec.as_ref().and_then(|s| s.unschedulable) == Some(true) {
        return Some("closed by an admin (cordon)".into());
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // A node with 8 GPUs, of which `works` work, and one extra condition.
    fn node(works: &str, condition: &str, xid: &str) -> Node {
        serde_json::from_value(json!({
            "metadata": { "name": "n" },
            "status": {
                "capacity": { "nvidia.com/gpu": "8" },
                "allocatable": { "nvidia.com/gpu": works },
                "conditions": [
                    { "type": "Ready", "status": "True" },
                    { "type": condition, "status": "True", "reason": xid }
                ]
            }
        }))
        .unwrap()
    }

    #[test]
    fn reads_the_number() {
        let line = "NVRM: Xid (PCI:0000:5a:00): 79, GPU has fallen off the bus.";
        assert_eq!(parse_xid(line), Some(79));
        assert_eq!(parse_xid("usb 1-1: new device"), None);
    }

    #[test]
    fn a_program_bug_is_not_a_broken_node() {
        assert_eq!(classify(79), Verdict::Error);
        assert_eq!(classify(31), Verdict::Program);
        assert_eq!(classify(9999), Verdict::Warning);
    }

    #[test]
    fn finds_sick_nodes() {
        let sick = node("8", "GpuError", "Xid79");
        assert_eq!(problem(&sick, false).unwrap(), "GPU error Xid79");
        let half = node("7", "Other", "");
        assert_eq!(problem(&half, false).unwrap(), "only 7 of 8 GPUs work");
        let good = node("8", "Other", "");
        assert_eq!(problem(&good, false), None);
    }

    #[test]
    fn a_warning_blocks_new_jobs_but_never_moves_a_running_one() {
        let warn = node("8", "GpuWarning", "Xid63");
        assert_eq!(problem(&warn, false).unwrap(), "GPU warning Xid63");
        assert_eq!(problem(&warn, true), None); // the user said: allow warnings
        assert_eq!(error(&warn), None);
    }

    #[test]
    fn understands_nvsentinel() {
        let xid = node("8", "SysLogsXIDError", "79");
        assert_eq!(error(&xid).unwrap(), "NVSentinel found SysLogsXIDError");
        let no_contact = node("8", "GpuDcgmConnectivityFailure", "");
        assert_eq!(error(&no_contact), None);
        let warn = node("8", "GpuWarning", "Xid63");
        assert_eq!(error(&warn), None);
    }
}
