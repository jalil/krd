pub mod health;
pub mod metrics;
pub mod plan;

use kube::{CustomResource, KubeSchema};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

/// Run a GPU job, but only on nodes without GPU errors.
#[derive(CustomResource, KubeSchema, Serialize, Deserialize, Clone, Debug)]
#[kube(
    group = "hpc.example.com",
    version = "v1alpha1",
    kind = "GPUJob",
    plural = "gpujobs",
    shortname = "gj",
    namespaced,
    status = "GPUJobStatus",
    printcolumn = r#"{"name":"Nodes","type":"integer","jsonPath":".spec.nodes"}"#,
    printcolumn = r#"{"name":"GPUs","type":"integer","jsonPath":".spec.gpusPerNode"}"#,
    printcolumn = r#"{"name":"Phase","type":"string","jsonPath":".status.phase"}"#,
    printcolumn = r#"{"name":"Message","type":"string","jsonPath":".status.message"}"#
)]
#[serde(rename_all = "camelCase")]
#[x_kube(validation = ("self == oldSelf", "a GPUJob can't change, create a new one"))]
#[x_kube(validation = ("!(self.testGpus && self.allowWarnings)",
    "testGpus finds doubtful nodes, so allowWarnings must be false"))]
pub struct GPUJobSpec {
    /// The container image to run.
    pub image: String,
    /// The shell command to run on every node.
    #[schemars(length(min = 1))]
    pub command: String,
    /// How many nodes the job needs. All of them start together, or none.
    #[serde(default = "one")]
    #[schemars(range(min = 1, max = 64))]
    pub nodes: u32,
    /// How many GPUs to use on each node.
    #[serde(default = "one")]
    #[schemars(range(min = 1, max = 8))]
    pub gpus_per_node: u32,
    /// Only use nodes with this label gpu=..., for example b200.
    pub gpu_type: Option<String>,
    /// Also use nodes that only have a GPU warning. Never those with an error.
    #[serde(default)]
    pub allow_warnings: bool,
    /// How often to start again if the program itself fails.
    #[serde(default)]
    #[schemars(range(min = 0, max = 10))]
    pub max_retries: u32,
    /// Stop the job after this many minutes. Each new attempt starts at zero.
    #[schemars(range(min = 1))]
    pub time_limit_minutes: Option<u32>,
    /// A waiting job with a higher number goes first.
    #[serde(default)]
    #[schemars(range(min = 0, max = 100))]
    pub priority: u32,
    /// The name of a storage claim (PVC). The job finds it at /checkpoints.
    pub checkpoint_claim: Option<String>,
    /// Test the GPUs on each node before the program starts.
    #[serde(default)]
    pub test_gpus: bool,
    /// Wait until one rack has room for all nodes of the job.
    #[serde(default)]
    pub one_rack: bool,
}

fn one() -> u32 {
    1
}

/// Filled in by the controller, never by the user.
#[derive(Serialize, Deserialize, JsonSchema, Clone, Debug, Default, PartialEq)]
#[serde(rename_all = "camelCase", default)]
pub struct GPUJobStatus {
    /// Waiting, Starting, Running, Done or Failed.
    pub phase: String,
    /// Why the job is in this phase, in plain words.
    pub message: String,
    /// The nodes this job runs on.
    pub nodes: Vec<String>,
    /// Goes up by 1 each time the job is started again.
    pub attempt: u32,
    /// How many times the program itself failed.
    pub failures: u32,
}
