use crate::{GPUJob, GPUJobSpec, GPUJobStatus, health};
use k8s_openapi::api::core::v1::{Node, Pod};
use kube::ResourceExt;
use std::collections::BTreeMap;

/// The one next step for a job. Deciding is separate from doing,
/// so we can test it without a cluster.
#[derive(Debug, PartialEq)]
pub enum Step {
    /// Not enough healthy nodes yet. Holds the reason.
    Wait(String),
    /// Create one Pod on each of these nodes.
    Start(Vec<String>),
    /// Remove the Pods and choose nodes again.
    StartAgain { why: String, program_failed: bool },
    /// The GPU test found a sick GPU: mark the node, then choose again.
    MarkNode(String),
    /// Nothing to do, only tell the user.
    Report { phase: &'static str, message: String },
}

/// Which node a Pod is on, or is meant for.
pub fn node_of(pod: &Pod) -> Option<String> {
    let spec = pod.spec.as_ref()?;
    let wanted = spec.node_selector.as_ref();
    let wanted = wanted.and_then(|s| s.get("kubernetes.io/hostname")).cloned();
    spec.node_name.clone().or(wanted)
}

pub fn phase(pod: &Pod) -> &str {
    pod.status.as_ref().and_then(|s| s.phase.as_deref()).unwrap_or("Pending")
}

fn gpus_of(pod: &Pod) -> i64 {
    let containers = pod.spec.iter().flat_map(|s| &s.containers);
    let limits = containers.map(|c| c.resources.as_ref().and_then(|r| r.limits.as_ref()));
    limits.map(health::amount).sum()
}

/// The exit code with which our GPU test says "this GPU is sick".
pub const SICK: i32 = 42;

/// How the GPU test in this Pod ended. None if it did not run or is not done.
fn test_result(pod: &Pod) -> Option<i32> {
    let all = pod.status.as_ref()?.init_container_statuses.as_ref()?;
    let test = all.iter().find(|c| c.name == "gpu-test")?;
    Some(test.state.as_ref()?.terminated.as_ref()?.exit_code)
}

/// Healthy nodes with enough free GPUs, the fullest first.
pub fn free_nodes(spec: &GPUJobSpec, nodes: &[Node], all_pods: &[Pod]) -> Vec<String> {
    let mut used: BTreeMap<String, i64> = BTreeMap::new();
    for p in all_pods {
        let finished = matches!(phase(p), "Succeeded" | "Failed");
        if let (false, Some(n)) = (finished, node_of(p)) {
            *used.entry(n).or_default() += gpus_of(p);
        }
    }
    let mut fits = vec![];
    for n in nodes {
        let healthy = health::problem(n, spec.allow_warnings).is_none();
        let kind = n.labels().get("gpu");
        let right_type = spec.gpu_type.is_none() || kind == spec.gpu_type.as_ref();
        let free = health::gpus(n) - used.get(&n.name_any()).unwrap_or(&0);
        if healthy && right_type && free >= spec.gpus_per_node as i64 {
            fits.push((free, n.name_any()));
        }
    }
    fits.sort();
    fits.into_iter().map(|(_, name)| name).collect()
}

/// Choose nodes that are close to each other. `free` has the fullest node first.
/// None means: there are enough nodes, but not in one rack.
pub fn choose(spec: &GPUJobSpec, nodes: &[Node], free: Vec<String>) -> Option<Vec<String>> {
    let need = spec.nodes as usize;
    // Sort the free nodes by rack: {"a": ["gpu-1", "gpu-2"], "b": [...]}
    let mut racks: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for name in free {
        let node = nodes.iter().find(|n| n.name_any() == name);
        let rack = node.and_then(|n| n.labels().get("rack").cloned());
        racks.entry(rack.unwrap_or_default()).or_default().push(name);
    }
    // Best: the smallest rack that is big enough. Bigger ones stay free.
    let mut racks: Vec<Vec<String>> = racks.into_values().collect();
    racks.sort_by_key(|r| r.len());
    if let Some(rack) = racks.iter().find(|r| r.len() >= need) {
        return Some(rack[..need].to_vec());
    }
    if spec.one_rack {
        return None;
    }
    // Second best: as few racks as possible, so start with the biggest.
    Some(racks.into_iter().rev().flatten().take(need).collect())
}

/// Did this job lose its place because of a broken node?
fn was_moved(job: &GPUJob) -> bool {
    let s = job.status.clone().unwrap_or_default();
    s.phase == "Waiting" && s.attempt > s.failures
}

/// Another waiting job that must start before me, if there is one.
/// First by priority. If that is equal, a moved job wins.
pub fn goes_first<'a>(me: &GPUJob, jobs: &'a [GPUJob]) -> Option<&'a GPUJob> {
    let rank = |j: &GPUJob| (j.spec.priority, was_moved(j));
    let waits = |j: &GPUJob| {
        let phase = j.status.as_ref().map(|s| s.phase.as_str());
        phase.unwrap_or("Waiting") == "Waiting"
    };
    jobs.iter().find(|j| waits(j) && rank(j) > rank(me))
}

/// `mine` are the Pods of this job, `all_pods` are the Pods of everybody.
pub fn decide(
    spec: &GPUJobSpec,
    status: &GPUJobStatus,
    nodes: &[Node],
    mine: &[Pod],
    all_pods: &[Pod],
) -> Step {
    // Not started yet: all nodes at once, or none.
    if mine.is_empty() {
        let free = free_nodes(spec, nodes, all_pods);
        let need = spec.nodes as usize;
        if free.len() < need {
            let mut why = format!("need {need} healthy free nodes, found {}", free.len());
            for n in nodes {
                if let Some(problem) = health::problem(n, spec.allow_warnings) {
                    why += &format!(". Avoiding {}: {problem}", n.name_any());
                }
            }
            return Step::Wait(why);
        }
        return match choose(spec, nodes, free) {
            Some(on) => Step::Start(on),
            None => Step::Wait(format!("no single rack has {need} healthy free nodes")),
        };
    }
    // Finished?
    let count = |want: &str| mine.iter().filter(|p| phase(p) == want).count();
    if count("Succeeded") == spec.nodes as usize {
        return Step::Report { phase: "Done", message: "finished".into() };
    }
    let again = |why: String| Step::StartAgain { why, program_failed: false };

    // Did one of our nodes get a GPU error? That is not the user's fault.
    for pod in mine.iter().filter(|p| phase(p) != "Succeeded") {
        let on = node_of(pod).unwrap_or_default();
        match nodes.iter().find(|n| n.name_any() == on) {
            None => return again(format!("{on} is gone")),
            Some(n) => {
                if let Some(why) = health::error(n) {
                    return again(format!("{on}: {why}"));
                }
            }
        }
    }
    // What did the GPU test say?
    for pod in mine {
        match test_result(pod) {
            None | Some(0) => {}
            Some(SICK) => return Step::MarkNode(node_of(pod).unwrap_or_default()),
            Some(code) => {
                let message = format!("the GPU test itself is broken (exit code {code})");
                return Step::Report { phase: "Failed", message };
            }
        }
    }
    // Did the job use up its time? Then trying again makes no sense.
    let reason = |p: &Pod| p.status.as_ref().and_then(|s| s.reason.clone());
    if mine.iter().any(|p| reason(p).as_deref() == Some("DeadlineExceeded")) {
        return Step::Report { phase: "Failed", message: "over the time limit".into() };
    }
    // Did the program fail, or did someone delete a Pod?
    if count("Failed") > 0 {
        if status.failures < spec.max_retries {
            let why = format!("the program failed, retry {} of {}",
                              status.failures + 1, spec.max_retries);
            return Step::StartAgain { why, program_failed: true };
        }
        return Step::Report { phase: "Failed", message: "the program failed".into() };
    }
    if mine.len() < spec.nodes as usize {
        return again("a Pod disappeared".into());
    }
    let running = count("Running") + count("Succeeded");
    if running == mine.len() {
        let on: Vec<String> = mine.iter().filter_map(node_of).collect();
        Step::Report { phase: "Running", message: format!("on {}", on.join(", ")) }
    } else {
        let message = format!("{running} of {} Pods running", mine.len());
        Step::Report { phase: "Starting", message }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn node(name: &str, error: bool) -> Node {
        let status = if error { "True" } else { "False" };
        serde_json::from_value(json!({
            "metadata": { "name": name },
            "status": {
                "capacity": { "nvidia.com/gpu": "8" },
                "allocatable": { "nvidia.com/gpu": "8" },
                "conditions": [
                    { "type": "Ready", "status": "True" },
                    { "type": "GpuError", "status": status, "reason": "Xid79" }
                ]
            }
        })).unwrap()
    }
    fn pod(on: &str, gpus: u32, phase: &str) -> Pod {
        serde_json::from_value(json!({
            "metadata": { "name": format!("p-{on}") },
            "spec": { "nodeName": on, "containers": [{ "name": "c",
                "resources": { "limits": { "nvidia.com/gpu": gpus.to_string() } } }] },
            "status": { "phase": phase }
        })).unwrap()
    }
    fn job(nodes: u32, gpus: u32) -> GPUJobSpec {
        serde_json::from_value(json!({ "image": "i", "command": "c",
            "nodes": nodes, "gpusPerNode": gpus })).unwrap()
    }
    // A plan for a brand new job. `busy` are Pods of other jobs.
    fn start(spec: GPUJobSpec, nodes: &[Node], busy: &[Pod]) -> Step {
        decide(&spec, &GPUJobStatus::default(), nodes, &[], busy)
    }
    // A plan for a job that already has Pods.
    fn go_on(spec: GPUJobSpec, nodes: &[Node], mine: &[Pod]) -> Step {
        decide(&spec, &GPUJobStatus::default(), nodes, mine, mine)
    }

    #[test]
    fn never_starts_on_a_node_with_an_error() {
        let nodes = [node("a", true), node("b", false)];
        assert_eq!(start(job(1, 8), &nodes, &[]), Step::Start(vec!["b".into()]));
    }

    #[test]
    fn starts_all_or_nothing() {
        let nodes = [node("a", true), node("b", false)];
        let why = "need 2 healthy free nodes, found 1. Avoiding a: GPU error Xid79";
        assert_eq!(start(job(2, 8), &nodes, &[]), Step::Wait(why.into()));
    }

    #[test]
    fn fills_the_fullest_node_first() {
        let nodes = [node("a", false), node("b", false)];
        let busy = [pod("b", 4, "Running")];
        assert_eq!(start(job(1, 4), &nodes, &busy), Step::Start(vec!["b".into()]));
        assert_eq!(start(job(1, 8), &nodes, &busy), Step::Start(vec!["a".into()]));
    }

    #[test]
    fn moves_away_when_the_node_breaks() {
        let step = go_on(job(1, 8), &[node("a", true)], &[pod("a", 8, "Running")]);
        assert!(matches!(step, Step::StartAgain { program_failed: false, .. }));
    }

    #[test]
    fn a_failing_program_is_not_retried_forever() {
        let step = go_on(job(1, 8), &[node("a", false)], &[pod("a", 8, "Failed")]);
        assert!(matches!(step, Step::Report { phase: "Failed", .. }));
    }

    #[test]
    fn the_time_limit_ends_the_job() {
        let mut spec = job(1, 8);
        spec.max_retries = 5; // must not matter
        let mut p = pod("a", 8, "Failed");
        p.status.as_mut().unwrap().reason = Some("DeadlineExceeded".into());
        let step = go_on(spec, &[node("a", false)], &[p]);
        let message = "over the time limit".into();
        assert_eq!(step, Step::Report { phase: "Failed", message });
    }

    #[test]
    fn the_important_job_goes_first() {
        let mut big = GPUJob::new("big", job(2, 8));
        big.spec.priority = 10;
        let small = GPUJob::new("small", job(1, 1));
        let all = [big.clone(), small.clone()];
        assert_eq!(goes_first(&small, &all).unwrap().name_any(), "big");
        assert!(goes_first(&big, &all).is_none());
    }

    #[test]
    fn a_moved_job_keeps_its_place_in_line() {
        let mut moved = GPUJob::new("moved", job(2, 8));
        let new = GPUJob::new("new", job(2, 8));
        let status = GPUJobStatus { phase: "Waiting".into(), attempt: 1, ..Default::default() };
        moved.status = Some(status);
        let all = [new.clone(), moved.clone()];
        assert_eq!(goes_first(&new, &all).unwrap().name_any(), "moved");
        assert!(goes_first(&moved, &all).is_none());
    }

    #[test]
    fn a_sick_gpu_and_a_broken_test_are_not_the_same() {
        let tested = |code: i32| {
            let mut p = pod("a", 8, "Failed");
            let result = json!([{ "name": "gpu-test", "image": "t", "imageID": "t",
                "ready": false, "restartCount": 0,
                "state": { "terminated": { "exitCode": code } } }]);
            let status = p.status.as_mut().unwrap();
            status.init_container_statuses = serde_json::from_value(result).unwrap();
            go_on(job(1, 8), &[node("a", false)], &[p])
        };
        assert_eq!(tested(SICK), Step::MarkNode("a".into()));
        // 127 means "command not found". That says nothing about the GPU.
        assert!(matches!(tested(127), Step::Report { phase: "Failed", .. }));
    }

    #[test]
    fn nodes_of_a_job_stay_close() {
        let in_rack = |name: &str, rack: &str| {
            let mut n = node(name, false);
            n.labels_mut().insert("rack".into(), rack.into());
            n
        };
        // Rack x has 1 free node, y has 2, z has 3.
        let nodes = [in_rack("a", "x"), in_rack("b", "y"), in_rack("c", "y"),
                     in_rack("d", "z"), in_rack("e", "z"), in_rack("f", "z")];
        let on = |names: &[&str]| Step::Start(names.iter().map(|n| n.to_string()).collect());
        assert_eq!(start(job(2, 8), &nodes, &[]), on(&["b", "c"]));
        assert_eq!(start(job(3, 8), &nodes, &[]), on(&["d", "e", "f"]));
        // Four nodes fit in no rack: use two racks, or wait if the user says so.
        assert_eq!(start(job(4, 8), &nodes, &[]), on(&["d", "e", "f", "b"]));
        let mut strict = job(4, 8);
        strict.one_rack = true;
        assert!(matches!(start(strict, &nodes, &[]), Step::Wait(_)));
    }
}
