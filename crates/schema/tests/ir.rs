//! The workflow IR and its parsing, tested through the crate's public API against a complete
//! workflow, [`workflow`], beside the crate's other schemas.
//!
//! The workflow stays whole, as the IR's golden fixture: every IR case is a change to it
//! (`workflow`, `fixture_with`).

#![expect(
    clippy::unwrap_used,
    reason = "a test helper fails the test that calls it"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::num::{NonZeroU32, NonZeroU64};

use expect_test::{Expect, expect};
use schema::sandbox::op::{
    self, CommandEnd, CommandStatus, LeaseRemaining, LeaseState, LeaseStatusReply, OpReply,
    TransferEnd, TransferStatus,
};
use schema::sandbox::{
    Endpoint, ExitStatus, Hello, HelloReply, MAX_ATTESTATION_BYTES, MAX_OP_PAYLOAD_BYTES,
    MAX_ROUTE_BYTES, MAX_TRANSFER_BYTES, RegistrationGrant, RelativePath, TlsIdentity, ToSandbox,
    command_env, command_stderr, command_stdin, command_stdout, pumpkin_dir, pumpkin_subdirs,
    read_hello, read_route, route,
};
use schema::workflow::{Class, Offers, Part, Placement, UsdPerHour, Workflow};
use schema::{ec2_boot, frame, ir};
use serde_json::{Value, json};
use test_support::workflow;

const HEX: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

/// [`workflow`] with `value` set at `pointer`, whose parent is an object.
fn fixture_with(pointer: &str, value: Value) -> Value {
    let mut ir = workflow();
    let (parent, key) = pointer.rsplit_once('/').unwrap();
    let parent = ir.pointer_mut(parent).unwrap().as_object_mut().unwrap();
    parent.insert(key.to_owned(), value);
    ir
}

/// Checks what becomes of each case against `expect`, a line each.
fn check<C: Case>(cases: impl IntoIterator<Item = C>, expect: &Expect) {
    let actual: Vec<String> = cases.into_iter().map(Case::outcome).collect();
    expect.assert_eq(&actual.join("\n"));
}

trait Case {
    fn outcome(self) -> String;
}

/// An IR, which parses, or fails to deserialize, or breaks rules, each at a place that resolves
/// in the IR's JSON.
impl Case for Value {
    fn outcome(self) -> String {
        serde_json::from_value::<ir::Workflow>(self).outcome()
    }
}

/// An IR as read, from a `Value` or from text.
impl Case for Result<ir::Workflow, serde_json::Error> {
    fn outcome(self) -> String {
        match self {
            Err(error) => error.to_string(),
            Ok(ir) => match Workflow::parse(&ir) {
                Ok(_) => "parsed".to_owned(),
                Err(errors) => {
                    let json = serde_json::to_value(&ir).unwrap();
                    for error in errors.as_slice() {
                        assert!(
                            json.pointer(error.at.ir.as_str()).is_some(),
                            "{error} resolves"
                        );
                    }
                    errors.to_string()
                }
            },
        }
    }
}

/// An IR placed on [`offered`]: each role, where it is placed, with its class's startup, or why
/// the IR fails to parse or be placed.
struct Placing(Value);

impl Case for Placing {
    fn outcome(self) -> String {
        let ir = serde_json::from_value::<ir::Workflow>(self.0).unwrap();
        let offered = offered();
        let placed = Workflow::parse(&ir)
            .and_then(|workflow| workflow.place(offered, |classes| classes))
            .map_err(|errors| errors.to_string());
        let (placed, providers) = match placed {
            Ok(placed) => placed,
            Err(error) => return error,
        };
        let roles = placed.workflow().roles().map(|(role, sandbox)| {
            let name = &sandbox.name;
            let Placement {
                provider,
                class,
                declared: _,
            } = placed.placement(role);
            let startup = placed.startup(role);
            format!("{name}, on `{provider}` in `{class}`, whose starts take at most {startup:?}")
        });
        let providers = providers
            .iter()
            .map(|(provider, _)| format!("`{provider}`"));
        let roles = roles.collect::<Vec<String>>().join("; ");
        format!(
            "{roles}; providers {}",
            providers.collect::<Vec<_>>().join(", ")
        )
    }
}

/// The trainer, needing what the case gives, placed on [`offered`] beside roles that fit
/// its smallest class: where it is placed, or why it can't be.
struct Needing(Value);

impl Case for Needing {
    fn outcome(self) -> String {
        let mut ir = workflow();
        ir["roles"][1]["needs"] = self.0.clone();
        let ir = serde_json::from_value::<ir::Workflow>(ir).unwrap();
        let offered = offered();
        let placed = Workflow::parse(&ir)
            .unwrap()
            .place(offered, |classes| classes);
        let at = match placed {
            Ok((placed, _)) => {
                let (trainer, _) = placed.workflow().roles().nth(1).unwrap();
                let placement = placed.placement(trainer);
                format!("`{}` `{}`", placement.provider, placement.class)
            }
            Err(errors) => errors.to_string(),
        };
        format!("{}: {at}", self.0)
    }
}

/// The trainer, needing what the case gives, refused by [`offered`]: each error, at `task.star`,
/// with each part of it marked as [`schema::workflow::ParseError::styled`] gives it.
struct Styled(Value);

impl Case for Styled {
    fn outcome(self) -> String {
        let mut ir = workflow();
        ir["roles"][1]["needs"] = self.0;
        let ir = serde_json::from_value::<ir::Workflow>(ir).unwrap();
        let placed = Workflow::parse(&ir)
            .unwrap()
            .place(offered(), |classes| classes);
        let errors = placed
            .err()
            .unwrap()
            .in_source(|at| format!("task.star (at {at})"));
        let marked = |part: Part, text: &str| format!("<{part:?}>{text}</{part:?}>");
        let styled = errors.as_slice().iter().map(|error| error.styled(marked));
        styled.collect::<Vec<String>>().join("\n")
    }
}

/// The classes that two providers offer, as an EC2 envelope and a Modal workspace might: on
/// `aws`, `judge`, `agent` and `judge_memory`, the last two alike, `judge_60`, and `ice_lake`,
/// which states its CPU's model; and on `gpus`, `h100` and `h100_4`, with GPUs and companions.
fn offered() -> BTreeMap<ir::Name, BTreeMap<ir::Name, Class>> {
    let name = valid::<ir::Name>;
    let flags = |flags: &[&str]| flags.iter().map(|flag| valid(flag)).collect();
    let offers = |cpus: u64, memory_gib: u64| Offers {
        cpu_millis: NonZeroU64::new(cpus * 1000).unwrap(),
        memory_bytes: NonZeroU64::new(memory_gib << 30).unwrap(),
        gpu: None,
        cpu_features: flags(&["avx2", "sse4_2"]),
        cpu_model: None,
        companions: false,
        assets: false,
    };
    let h100 = |count, cpus, memory_gib| {
        let model = valid("NVIDIA H100 80GB HBM3");
        let count = NonZeroU32::new(count).unwrap();
        Offers {
            gpu: Some(ir::Gpu { count, model }),
            cpu_features: BTreeSet::new(),
            companions: true,
            ..offers(cpus, memory_gib)
        }
    };
    let class = |provider: &str, class: &str, offers, startup_seconds| {
        let declared = Class {
            offers,
            startup_seconds: NonZeroU64::new(startup_seconds).unwrap(),
            usd_per_hour: None,
        };
        (name(provider), name(class), declared)
    };
    let avx512 = flags(&["avx2", "avx512f", "sse4_2"]);
    let ice_lake = Offers {
        cpu_features: avx512.clone(),
        cpu_model: Some(valid(XEON)),
        ..offers(4, 16)
    };
    let classes = [
        class("aws", "judge", offers(8, 16), 60),
        class("aws", "agent", offers(8, 64), 30),
        class("aws", "judge_memory", offers(8, 64), 60),
        class(
            "aws",
            "judge_60",
            Offers {
                cpu_features: avx512,
                ..offers(64, 128)
            },
            60,
        ),
        class("aws", "ice_lake", ice_lake, 60),
        class("gpus", "h100", h100(1, 8, 64), 600),
        class("gpus", "h100_4", h100(4, 32, 256), 600),
    ];
    let mut offered: BTreeMap<_, BTreeMap<_, _>> = BTreeMap::new();
    for (provider, class, declared) in classes {
        offered.entry(provider).or_default().insert(class, declared);
    }
    offered
}

/// The CPU model that [`offered`]'s `ice_lake` states.
const XEON: &str = "Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz";

/// An op's reply as JSON, which reads as the reply shown and writes back as itself, or fails to
/// read.
struct Reply(&'static str);

impl Case for Reply {
    fn outcome(self) -> String {
        match serde_json::from_str::<OpReply>(self.0) {
            Err(error) => error.to_string(),
            Ok(reply) => match serde_json::to_string(&reply).unwrap() {
                json if json == self.0 => format!("{reply:?}"),
                json => format!("{reply:?}, written back as {json}"),
            },
        }
    }
}

/// A hello as JSON, which reads as the hello shown and writes back as itself, or is refused.
struct HelloJson(&'static str);

impl Case for HelloJson {
    fn outcome(self) -> String {
        match serde_json::from_str::<Hello>(self.0) {
            Err(error) => error.to_string(),
            Ok(hello) => match serde_json::to_string(&hello).unwrap() {
                json if json == self.0 => format!("{hello:?}"),
                json => format!("{hello:?}, written back as {json}"),
            },
        }
    }
}

/// A hello's frame, of a message and a body of so many bytes, and what reading it gives. A body
/// over the most an attestation holds is left out, as a reader refuses it from its length.
struct HelloFrame(&'static str, usize);

impl Case for HelloFrame {
    fn outcome(self) -> String {
        let Self(message, body_bytes) = self;
        let mut bytes = Vec::new();
        bytes.extend(u32::try_from(message.len()).unwrap().to_be_bytes());
        bytes.extend(message.as_bytes());
        bytes.extend(u32::try_from(body_bytes).unwrap().to_be_bytes());
        if body_bytes <= MAX_ATTESTATION_BYTES {
            bytes.resize(bytes.len() + body_bytes, b'a');
        }
        let read = match read_hello(&mut &*bytes) {
            Ok(Some((hello, attestation))) => {
                let bytes = attestation
                    .as_ref()
                    .map(|attestation| attestation.bytes().len());
                format!("{hello:?}, {attestation:?} of {bytes:?} bytes")
            }
            Ok(None) => "nothing".to_owned(),
            Err(error) => format!("{:?}: {error}", error.kind()),
        };
        format!("{message} and {body_bytes} bytes: {read}")
    }
}

/// An answer to a hello as JSON, which reads as the answer shown, or is refused.
struct ReplyJson(&'static str);

impl Case for ReplyJson {
    fn outcome(self) -> String {
        match serde_json::from_str::<HelloReply>(self.0) {
            Ok(reply) => format!("{reply:?}"),
            Err(error) => error.to_string(),
        }
    }
}

struct Grants(&'static str, &'static str);

impl Case for Grants {
    fn outcome(self) -> String {
        let grant = |digits: &str| RegistrationGrant::try_from(digits.to_owned()).unwrap();
        let equal = grant(self.0) == grant(self.1);
        format!("{} == {}: {equal}", self.0, self.1)
    }
}

/// The bytes a peer sent before its connection ended, and what reading a frame of them gives.
struct Frame(&'static [u8]);

impl Case for Frame {
    fn outcome(self) -> String {
        match frame::read::<Value>(&mut &*self.0) {
            Ok(read) => format!("{:?}: {read:?}", self.0),
            Err(error) => format!("{:?}: {:?}", self.0, error.kind()),
        }
    }
}

fn valid<T: TryFrom<String, Error = String>>(value: &str) -> T {
    T::try_from(value.to_owned()).unwrap()
}

/// A relative path below an absolute one, as a role's commands find a path of the in-sandbox
/// contract below `pumpkin_dir()`.
struct Joined(ir::AbsolutePath, RelativePath);

impl Case for Joined {
    fn outcome(self) -> String {
        self.0.join(&self.1).to_string()
    }
}

/// A command's environment as its IR gives it, and as the command runs with it.
struct CommandEnv(Value);

impl Case for CommandEnv {
    fn outcome(self) -> String {
        let env: ir::Env = serde_json::from_value(self.0.clone()).unwrap();
        let runs = serde_json::to_string(&command_env(&env)).unwrap();
        format!("{} runs as {runs}", self.0)
    }
}

#[test]
#[expect(clippy::too_many_lines, reason = "most of it is the snapshots")]
fn placement() {
    let gib = |gib: u64| gib << 30;
    let h100 = |count: u32| json!({ "count": count, "model": "NVIDIA H100 80GB HBM3" });
    let small = |more: Value| {
        let mut needs = json!({ "cpu_millis": 2000, "memory_bytes": gib(2) });
        needs
            .as_object_mut()
            .unwrap()
            .extend(more.as_object().unwrap().clone());
        Needing(needs)
    };
    check(
        [
            small(json!({})),
            small(json!({ "cpu_millis": 8000, "memory_bytes": gib(16) })),
            small(json!({ "cpu_millis": 8001 })),
            small(json!({ "cpu_millis": 60_000, "memory_bytes": gib(100) })),
            small(json!({ "memory_bytes": gib(32) })),
            small(json!({ "cpu_features": ["avx512f"] })),
            small(json!({ "cpu_model": XEON })),
            small(json!({ "gpu": h100(1) })),
            small(json!({ "gpu": h100(4), "cpu_millis": 16_000, "memory_bytes": gib(128) })),
        ],
        &expect![[r#"
            {"cpu_millis":2000,"memory_bytes":2147483648}: `aws` `judge`
            {"cpu_millis":8000,"memory_bytes":17179869184}: `aws` `judge`
            {"cpu_millis":8001,"memory_bytes":2147483648}: `aws` `judge_60`
            {"cpu_millis":60000,"memory_bytes":107374182400}: `aws` `judge_60`
            {"cpu_millis":2000,"memory_bytes":34359738368}: `aws` `agent`
            {"cpu_features":["avx512f"],"cpu_millis":2000,"memory_bytes":2147483648}: `aws` `judge_60`
            {"cpu_millis":2000,"cpu_model":"Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz","memory_bytes":2147483648}: `aws` `ice_lake`
            {"cpu_millis":2000,"gpu":{"count":1,"model":"NVIDIA H100 80GB HBM3"},"memory_bytes":2147483648}: `gpus` `h100`
            {"cpu_millis":16000,"gpu":{"count":4,"model":"NVIDIA H100 80GB HBM3"},"memory_bytes":137438953472}: `gpus` `h100_4`"#]],
    );
    check(
        [
            small(json!({ "cpu_millis": 128_000 })),
            small(json!({ "memory_bytes": gib(512) })),
            small(json!({ "cpu_features": ["amx_tile", "avx512f"] })),
            small(json!({ "cpu_model": XEON, "cpu_millis": 8000 })),
            small(json!({ "cpu_model": "AMD EPYC 7R13 Processor" })),
            small(json!({ "gpu": h100(2) })),
        ],
        &expect![[r#"
            {"cpu_millis":128000,"memory_bytes":2147483648}: error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 128 CPUs, 2.0 GiB
              = `aws/agent`: 8 CPUs
              = `aws/ice_lake`: 4 CPUs, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
              = `aws/judge`: 8 CPUs
              = `aws/judge_60`: 64 CPUs
              = `aws/judge_memory`: 8 CPUs
              = `gpus/h100`: 8 CPUs, 1 × `NVIDIA H100 80GB HBM3` (only for roles that need it)
              = `gpus/h100_4`: 32 CPUs, 4 × `NVIDIA H100 80GB HBM3` (only for roles that need it)
              = help: add a class with at least 128 CPUs and 2.0 GiB,
                      or lower the role's `cpu_millis` to 64000, which `aws/judge_60` offers
            {"cpu_millis":2000,"memory_bytes":549755813888}: error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 2 CPUs, 512.0 GiB
              = `aws/agent`: 64.0 GiB
              = `aws/ice_lake`: 16.0 GiB, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
              = `aws/judge`: 16.0 GiB
              = `aws/judge_60`: 128.0 GiB
              = `aws/judge_memory`: 64.0 GiB
              = `gpus/h100`: 64.0 GiB, 1 × `NVIDIA H100 80GB HBM3` (only for roles that need it)
              = `gpus/h100_4`: 256.0 GiB, 4 × `NVIDIA H100 80GB HBM3` (only for roles that need it)
              = help: add a class with at least 2 CPUs and 512.0 GiB,
                      or lower the role's `memory_bytes` to 137438953472 (128.0 GiB), which `aws/judge_60` offers
            {"cpu_features":["amx_tile","avx512f"],"cpu_millis":2000,"memory_bytes":2147483648}: error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 2 CPUs, 2.0 GiB, the CPU flags `amx_tile`, `avx512f`
              = `aws/agent`: without `amx_tile`, `avx512f`
              = `aws/ice_lake`: without `amx_tile`, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
              = `aws/judge`: without `amx_tile`, `avx512f`
              = `aws/judge_60`: without `amx_tile`
              = `aws/judge_memory`: without `amx_tile`, `avx512f`
              = `gpus/h100`: 1 × `NVIDIA H100 80GB HBM3` (only for roles that need it), without `amx_tile`, `avx512f`
              = `gpus/h100_4`: 4 × `NVIDIA H100 80GB HBM3` (only for roles that need it), without `amx_tile`, `avx512f`
              = help: add a class with the CPU flags `amx_tile`, `avx512f`, and at least 2 CPUs and 2.0 GiB
            {"cpu_millis":8000,"cpu_model":"Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz","memory_bytes":2147483648}: error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 8 CPUs, 2.0 GiB, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz`
              = `aws/agent`: no stated CPU model
              = `aws/ice_lake`: 4 CPUs
              = `aws/judge`: no stated CPU model
              = `aws/judge_60`: no stated CPU model
              = `aws/judge_memory`: no stated CPU model
              = `gpus/h100`: 1 × `NVIDIA H100 80GB HBM3` (only for roles that need it), no stated CPU model
              = `gpus/h100_4`: 4 × `NVIDIA H100 80GB HBM3` (only for roles that need it), no stated CPU model
              = help: add a class with CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz`, and at least 8 CPUs and 2.0 GiB,
                      or lower the role's `cpu_millis` to 4000, which `aws/ice_lake` offers
            {"cpu_millis":2000,"cpu_model":"AMD EPYC 7R13 Processor","memory_bytes":2147483648}: error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 2 CPUs, 2.0 GiB, CPU `AMD EPYC 7R13 Processor`
              = `aws/agent`: no stated CPU model
              = `aws/ice_lake`: CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz`
              = `aws/judge`: no stated CPU model
              = `aws/judge_60`: no stated CPU model
              = `aws/judge_memory`: no stated CPU model
              = `gpus/h100`: 1 × `NVIDIA H100 80GB HBM3` (only for roles that need it), no stated CPU model
              = `gpus/h100_4`: 4 × `NVIDIA H100 80GB HBM3` (only for roles that need it), no stated CPU model
              = help: add a class with CPU `AMD EPYC 7R13 Processor`, and at least 2 CPUs and 2.0 GiB,
                      or change the role's `cpu_model` to `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz`, which `aws/ice_lake` states
            {"cpu_millis":2000,"gpu":{"count":2,"model":"NVIDIA H100 80GB HBM3"},"memory_bytes":2147483648}: error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 2 CPUs, 2.0 GiB, 2 × `NVIDIA H100 80GB HBM3`
              = `aws/agent`: no GPU
              = `aws/ice_lake`: no GPU, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
              = `aws/judge`: no GPU
              = `aws/judge_60`: no GPU
              = `aws/judge_memory`: no GPU
              = `gpus/h100`: 1 × `NVIDIA H100 80GB HBM3`
              = `gpus/h100_4`: 4 × `NVIDIA H100 80GB HBM3`
              = help: add a class with 2 × `NVIDIA H100 80GB HBM3`, and at least 2 CPUs and 2.0 GiB,
                      or change the role's `gpu` to 1 × `NVIDIA H100 80GB HBM3`, which `gpus/h100` has,
                      or change the role's `gpu` to 4 × `NVIDIA H100 80GB HBM3`, which `gpus/h100_4` has"#]],
    );
    // Past what any class offers: 8 GPUs, where the most is 4, and one thousandth of a CPU over
    // the most, 64.
    let mut unplaced = workflow();
    unplaced["roles"][0]["needs"]["gpu"] = h100(8);
    unplaced["roles"][2]["needs"]["cpu_millis"] = json!(64_001);
    check(
        [Placing(workflow()), Placing(unplaced)],
        &expect![[r#"
            agent, on `aws` in `agent`, whose starts take at most 30s; trainer, on `aws` in `judge`, whose starts take at most 60s; final_judge, on `aws` in `judge`, whose starts take at most 60s; providers `aws`
            error: role `agent` fits no class of sandbox
              --> roles[0].needs: 8 CPUs, 32.0 GiB, 8 × `NVIDIA H100 80GB HBM3`
              = `aws/agent`: no GPU
              = `aws/ice_lake`: 4 CPUs, 16.0 GiB, no GPU, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
              = `aws/judge`: 16.0 GiB, no GPU
              = `aws/judge_60`: no GPU
              = `aws/judge_memory`: no GPU
              = `gpus/h100`: 1 × `NVIDIA H100 80GB HBM3`
              = `gpus/h100_4`: 4 × `NVIDIA H100 80GB HBM3`
              = help: add a class with 8 × `NVIDIA H100 80GB HBM3`, and at least 8 CPUs and 32.0 GiB,
                      or change the role's `gpu` to 1 × `NVIDIA H100 80GB HBM3`, which `gpus/h100` has,
                      or change the role's `gpu` to 4 × `NVIDIA H100 80GB HBM3`, which `gpus/h100_4` has
            error: role `final_judge` fits no class of sandbox
              --> roles[2].needs: 64.001 CPUs, 2.0 GiB
              = `aws/agent`: 8 CPUs
              = `aws/ice_lake`: 4 CPUs, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
              = `aws/judge`: 8 CPUs
              = `aws/judge_60`: 64 CPUs
              = `aws/judge_memory`: 8 CPUs
              = `gpus/h100`: 8 CPUs, 1 × `NVIDIA H100 80GB HBM3` (only for roles that need it)
              = `gpus/h100_4`: 32 CPUs, 4 × `NVIDIA H100 80GB HBM3` (only for roles that need it)
              = help: add a class with at least 64.001 CPUs and 2.0 GiB,
                      or lower the role's `cpu_millis` to 64000, which `aws/judge_60` offers"#]],
    );
    check(
        [Styled(
            json!({ "cpu_millis": 2000, "memory_bytes": gib(2), "gpu": h100(2) }),
        )],
        &expect![[r#"
        <Error>error:</Error> <Message>role `trainer` fits no class of sandbox</Message>
          <Margin>--></Margin> task.star (at /roles/1/needs): roles[1].needs: 2 CPUs, 2.0 GiB, 2 × `NVIDIA H100 80GB HBM3`
          <Margin>=</Margin> `aws/agent`: no GPU
          <Margin>=</Margin> `aws/ice_lake`: no GPU, CPU `Intel(R) Xeon(R) Platinum 8375C CPU @ 2.90GHz` (only for roles that need it)
          <Margin>=</Margin> `aws/judge`: no GPU
          <Margin>=</Margin> `aws/judge_60`: no GPU
          <Margin>=</Margin> `aws/judge_memory`: no GPU
          <Margin>=</Margin> `gpus/h100`: 1 × `NVIDIA H100 80GB HBM3`
          <Margin>=</Margin> `gpus/h100_4`: 4 × `NVIDIA H100 80GB HBM3`
          <Margin>=</Margin> <Help>help:</Help> add a class with 2 × `NVIDIA H100 80GB HBM3`, and at least 2 CPUs and 2.0 GiB,
                  or change the role's `gpu` to 1 × `NVIDIA H100 80GB HBM3`, which `gpus/h100` has,
                  or change the role's `gpu` to 4 × `NVIDIA H100 80GB HBM3`, which `gpus/h100_4` has"#]],
    );
}

/// Where the gateway dials a sandbox that listens: a DNS name and a port, which parse, or are
/// refused.
struct At<'a>(&'a str, u16);

impl Case for At<'_> {
    fn outcome(self) -> String {
        match Endpoint::new(self.0.to_owned(), self.1) {
            Ok(endpoint) => format!("`{endpoint}` parsed"),
            Err(error) => error,
        }
    }
}

#[test]
fn endpoints() {
    let long = format!("{}.example", "a".repeat(64));
    check(
        [
            At("ta-01k9-7434-xyz.w.modal.host", 443),
            At("localhost", 7434),
            At("", 443),
            At("127.0.0.1:443", 443),
            At("127.0.0.1", 443),
            At("1.example", 443),
            At("-edge.example", 443),
            At(&long, 443),
            At("edge..example", 443),
            At("edge.example", 0),
        ],
        &expect![[r#"
            `ta-01k9-7434-xyz.w.modal.host:443` parsed
            `localhost:7434` parsed
            `` is not a DNS name: give the name the endpoint's certificate is for, such as `ta-1.w.modal.host`
            `127.0.0.1:443` is not a DNS name: give the name the endpoint's certificate is for, such as `ta-1.w.modal.host`
            `127.0.0.1` is not a DNS name: give the name the endpoint's certificate is for, such as `ta-1.w.modal.host`
            `1.example:443` parsed
            `-edge.example` is not a DNS name: give the name the endpoint's certificate is for, such as `ta-1.w.modal.host`
            `aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa.example` is not a DNS name: give the name the endpoint's certificate is for, such as `ta-1.w.modal.host`
            `edge..example` is not a DNS name: give the name the endpoint's certificate is for, such as `ta-1.w.modal.host`
            port 0 of `edge.example` is no endpoint's: give the port it serves"#]],
    );
}

/// A class's price as JSON, and how it writes back, or why it is refused.
struct Price(Value);

impl Case for Price {
    fn outcome(self) -> String {
        match serde_json::from_value::<UsdPerHour>(self.0.clone()) {
            Ok(price) => format!("{} writes as {}", self.0, json!(price)),
            Err(error) => error.to_string(),
        }
    }
}

#[test]
fn prices() {
    check(
        [
            Price(json!(0)),
            Price(json!(0.3672)),
            Price(json!(0.000_001)),
            Price(json!(1_000_000)),
            Price(json!(0.000_000_4)),
            Price(json!(0.123_456_7)),
            Price(json!(-0.000_001)),
            Price(json!(1_000_000.000_001)),
        ],
        &expect![[r#"
            0 writes as 0.0
            0.3672 writes as 0.3672
            1e-6 writes as 1e-6
            1000000 writes as 1000000.0
            4e-7 writes as 0.0
            0.1234567 writes as 0.123457
            -0.000001 is not a price in dollars an hour: give one from 0 to 1000000, such as 0.3672
            1000000.000001 is not a price in dollars an hour: give one from 0 to 1000000, such as 0.3672"#]],
    );
}

#[test]
fn op_replies() {
    check(
        [
            Reply(
                r#"{"kind":"status","job":1,"state":"queued","remaining":{"calls":99,"seconds":null}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":1,"state":"running","remaining":{"calls":99,"seconds":12000}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":1,"state":"completed","returned":{"metrics":{"solved":3},"raw_score":3},"remaining":{"calls":99,"seconds":11993}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":2,"state":"completed","returned":{"failure":"wrong answer","raw_score":null},"model_requests_over_budget":1,"remaining":{"calls":98,"seconds":11990}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":3,"state":"errored","failure":{"code":"call_timeout","message":"the call ran past its timeout"},"remaining":{"calls":97,"seconds":0}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":4,"state":"errored","failure":{"code":"call_error","message":"the call's body failed: the run's record says why"},"model_requests_over_budget":3,"remaining":{"calls":96,"seconds":0}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":1,"state":"running","returned":{},"remaining":{"calls":null,"seconds":null}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":1,"state":"running","model_requests_over_budget":1,"remaining":{"calls":null,"seconds":null}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":1,"state":"completed","remaining":{"calls":null,"seconds":null}}"#,
            ),
            Reply(
                r#"{"kind":"status","job":1,"state":"errored","returned":{},"failure":{"code":"call_error","message":"the call's body failed: the run's record says why"},"remaining":{"calls":null,"seconds":null}}"#,
            ),
        ],
        &expect![[r#"
            Status(StatusReply { job: 1, state: Queued, remaining: Remaining { calls: Some(99), seconds: None } })
            Status(StatusReply { job: 1, state: Running, remaining: Remaining { calls: Some(99), seconds: Some(12000) } })
            Status(StatusReply { job: 1, state: Completed { returned: Returned({"metrics": Object {"solved": Number(3)}, "raw_score": Number(3)}), model_requests_over_budget: None }, remaining: Remaining { calls: Some(99), seconds: Some(11993) } })
            Status(StatusReply { job: 2, state: Completed { returned: Returned({"failure": String("wrong answer"), "raw_score": Null}), model_requests_over_budget: Some(1) }, remaining: Remaining { calls: Some(98), seconds: Some(11990) } })
            Status(StatusReply { job: 3, state: Errored { failure: Failure { code: CallTimeout, message: "the call ran past its timeout" }, model_requests_over_budget: None }, remaining: Remaining { calls: Some(97), seconds: Some(0) } })
            Status(StatusReply { job: 4, state: Errored { failure: Failure { code: CallError, message: "the call's body failed: the run's record says why" }, model_requests_over_budget: Some(3) }, remaining: Remaining { calls: Some(96), seconds: Some(0) } })
            a job that hasn't ended has no result: give it neither `returned` nor `failure`
            a job that hasn't ended has no count of model requests over budget yet: give it no `model_requests_over_budget`
            a completed job has a result: give it `returned`, and no `failure`
            an errored job has no result: give it `failure`, and no `returned`"#]],
    );
}

/// An op's call as JSON, which reads as the call shown and writes back as itself, or fails to read.
struct Call(String);

impl Case for Call {
    fn outcome(self) -> String {
        match serde_json::from_str::<op::OpCall>(&self.0) {
            Err(error) => error.to_string(),
            Ok(call) => match serde_json::to_string(&call).unwrap() {
                json if json == self.0 => format!("{call:?}"),
                json => format!("{call:?}, written back as {json}"),
            },
        }
    }
}

// An op on `main` is written without its container.
#[test]
fn lease_op_containers() {
    let op = |op: &str| {
        Call(format!(
            r#"{{"kind":"session","grant":"gpu","op":{{{op}}}}}"#
        ))
    };
    let run = r#""argv":["true"],"timeout_seconds":null"#;
    check(
        [
            op(&format!(r#""kind":"run","lease":0,{run}"#)),
            op(&format!(
                r#""kind":"run","lease":0,"container":"main",{run}"#
            )),
            op(&format!(
                r#""kind":"run","lease":0,"container":"scheduler",{run}"#
            )),
        ],
        &expect![[r#"
            Session { grant: Name("gpu"), op: Run { lease: 0, container: Main, argv: Argv { program: "true", args: [] }, timeout_seconds: None } }
            Session { grant: Name("gpu"), op: Run { lease: 0, container: Main, argv: Argv { program: "true", args: [] }, timeout_seconds: None } }, written back as {"kind":"session","grant":"gpu","op":{"kind":"run","lease":0,"argv":["true"],"timeout_seconds":null}}
            Session { grant: Name("gpu"), op: Run { lease: 0, container: Companion(CompanionName("scheduler")), argv: Argv { program: "true", args: [] }, timeout_seconds: None } }"#]],
    );
}

/// An output's end, as a lease's status gives it ([`op::output_tail`]): how many characters it
/// keeps, and how many bytes they take as JSON writes them.
struct Tail(&'static str, Vec<u8>);

impl Case for Tail {
    fn outcome(self) -> String {
        let Self(name, output) = self;
        let tail = op::output_tail(&output);
        let json = serde_json::to_string(&tail).unwrap().len() - 2;
        format!(
            "{name}: {} characters, {json} bytes as JSON",
            tail.chars().count()
        )
    }
}

/// A lease's status with every field at its largest, `last` as given, in a reply's frame: how
/// many bytes the frame's message takes, or why it can't be written.
struct Largest(op::Last);

impl Case for Largest {
    fn outcome(self) -> String {
        let reason = "\u{1}".repeat(op::REASON_BYTES);
        let status = LeaseStatusReply {
            lease: u64::MAX,
            state: LeaseState::Starting,
            elapsed_seconds: u64::MAX,
            busy_seconds: u64::MAX,
            idle_seconds: u64::MAX,
            failure: Some(reason),
            last: Some(self.0),
            remaining: LeaseRemaining {
                instances: u32::MAX,
                instance_seconds: u64::MAX,
                cumulative_seconds: Some(u64::MAX),
                commands: Some(u64::MAX),
            },
        };
        let message = ToSandbox::OpReply {
            op: u32::MAX,
            reply: OpReply::LeaseStatus(status),
        };
        match frame::write(&mut Vec::new(), &message, &[]) {
            Ok(()) => format!("{} bytes", serde_json::to_vec(&message).unwrap().len()),
            Err(error) => error.to_string(),
        }
    }
}

#[test]
fn lease_status_bound() {
    let worst = || op::output_tail(&vec![1; 2 * op::OUTPUT_TAIL_BYTES]);
    check(
        [
            Tail("text", b"x".repeat(2 * op::OUTPUT_TAIL_BYTES)),
            Tail("short", b"GPU 0\n".to_vec()),
            Tail("control bytes", vec![1; 2 * op::OUTPUT_TAIL_BYTES]),
            Tail("quotes", b"\"".repeat(2 * op::OUTPUT_TAIL_BYTES)),
            Tail("invalid UTF-8", vec![0xff; 2 * op::OUTPUT_TAIL_BYTES]),
            Tail(
                "a character cut",
                format!("{}x", "é".repeat(op::OUTPUT_TAIL_BYTES)).into_bytes(),
            ),
        ],
        &expect![[r#"
            text: 21504 characters, 21504 bytes as JSON
            short: 6 characters, 7 bytes as JSON
            control bytes: 3584 characters, 21504 bytes as JSON
            quotes: 10752 characters, 21504 bytes as JSON
            invalid UTF-8: 7168 characters, 21504 bytes as JSON
            a character cut: 10752 characters, 21503 bytes as JSON"#]],
    );
    check(
        [
            Largest(op::Last::Command(CommandStatus {
                command: u64::MAX,
                end: Some(CommandEnd::Exited(ExitStatus::Signal(i32::MIN))),
                stdout: worst(),
                stderr: worst(),
            })),
            Largest(op::Last::Transfer(TransferStatus {
                transfer: u64::MAX,
                end: Some(TransferEnd::Failed("\u{1}".repeat(op::REASON_BYTES))),
            })),
        ],
        &expect![[r#"
            61951 bytes
            37333 bytes"#]],
    );
}

#[test]
fn hellos_and_frames() {
    check(
        [
            HelloJson(r#"{"version":4}"#),
            HelloJson(r#"{"version":3,"grant":"00112233445566778899aabbccddeeff"}"#),
            HelloJson(r#"{"version":4,"grant":"00112233445566778899aabbccddeeff"}"#),
            HelloJson(r#"{"version":4,"gpus":["NVIDIA A100-SXM4-80GB","NVIDIA H100 80GB HBM3"]}"#),
            HelloJson(r#"{"version":4,"gpus":["NVIDIA A100\u0000"]}"#),
        ],
        &expect![[r#"
            Hello { gpus: None }
            sandboxd speaks sandbox protocol 3: expected 4, which this gateway speaks, as a sandboxd built from the same Pumpkin does
            the hello isn't of sandbox protocol 4's form: unknown field `grant`, expected `version` or `gpus`
            Hello { gpus: Some([GpuModel("NVIDIA A100-SXM4-80GB"), GpuModel("NVIDIA H100 80GB HBM3")]) }
            the hello isn't of sandbox protocol 4's form: `NVIDIA A100\0` is not a GPU's model: use one as `nvidia-smi` names it, such as `NVIDIA H100 80GB HBM3`"#]],
    );
    check(
        [
            Grants(
                "00112233445566778899aabbccddeeff",
                "00112233445566778899aabbccddeeff",
            ),
            Grants(
                "00112233445566778899aabbccddeeff",
                "10112233445566778899aabbccddeeff",
            ),
            Grants(
                "00112233445566778899aabbccddeeff",
                "00112233445566778899aabbccddeefe",
            ),
            Grants(
                "00112233445566778899aabbccddeeff",
                "01102233445566778899aabbccddeeff",
            ),
        ],
        &expect![[r#"
            00112233445566778899aabbccddeeff == 00112233445566778899aabbccddeeff: true
            00112233445566778899aabbccddeeff == 10112233445566778899aabbccddeeff: false
            00112233445566778899aabbccddeeff == 00112233445566778899aabbccddeefe: false
            00112233445566778899aabbccddeeff == 01102233445566778899aabbccddeeff: false"#]],
    );
    // A connection that ends between frames ends the session; one that ends within a frame's
    // length is cut.
    check(
        [Frame(b""), Frame(b"\0\0")],
        &expect![[r#"
        []: None
        [0, 0]: UnexpectedEof"#]],
    );
}

#[test]
fn hello_bodies_and_answers() {
    check(
        [
            HelloFrame(r#"{"version":4}"#, 0),
            HelloFrame(r#"{"version":4}"#, MAX_ATTESTATION_BYTES),
            HelloFrame(r#"{"version":4}"#, MAX_ATTESTATION_BYTES + 1),
            HelloFrame(r#"{"version":3}"#, MAX_ATTESTATION_BYTES + 1),
        ],
        &expect![[r#"
            {"version":4} and 0 bytes: Hello { gpus: None }, None of None bytes
            {"version":4} and 4096 bytes: Hello { gpus: None }, Some(Attestation(..)) of Some(4096) bytes
            {"version":4} and 4097 bytes: InvalidData: the hello's body is 4097 bytes: a hello's holds at most 4096
            {"version":3} and 4097 bytes: InvalidData: sandboxd speaks sandbox protocol 3: expected 4, which this gateway speaks, as a sandboxd built from the same Pumpkin does"#]],
    );
    check(
        [
            ReplyJson(r#"{"type":"accepted","grant":"00112233445566778899aabbccddeeff"}"#),
            ReplyJson(r#"{"type":"accepted","grant":"00112233445566778899AABBCCDDEEFF"}"#),
            ReplyJson(r#"{"type":"accepted","grant":"00112233445566778899aabbccddee"}"#),
            ReplyJson(r#"{"type":"accepted","grant":"00112233445566778899aabbccddeefg"}"#),
        ],
        &expect![[r#"
            Accepted { grant: Some(RegistrationGrant(..)) }
            the registration grant isn't 32 lowercase hexadecimal digits: present the one the gateway issued for the sandbox
            the registration grant isn't 32 lowercase hexadecimal digits: present the one the gateway issued for the sandbox
            the registration grant isn't 32 lowercase hexadecimal digits: present the one the gateway issued for the sandbox"#]],
    );
}

/// What a peer sent a relay first, and what reading its route gives and leaves unread.
struct Routed(Vec<u8>);

impl Case for Routed {
    fn outcome(self) -> String {
        let mut unread = &*self.0;
        let read = match read_route(&mut unread) {
            Ok(companion) => format!("a route to `{companion}`"),
            Err(error) => format!("{:?}: {error}", error.kind()),
        };
        let (sent, unread) = (self.0.len(), unread.len());
        format!("{sent} bytes: {read}, with {unread} left unread")
    }
}

#[test]
fn routes() {
    let longest = format!("a{}", "-0".repeat(31));
    let sent = |companion: &str| {
        let mut sent = route(&valid(companion)).into_bytes();
        sent.extend(b"what follows");
        Routed(sent)
    };
    check(
        [
            sent("db"),
            sent(&longest),
            Routed(b"db".to_vec()),
            Routed(vec![b'a'; MAX_ROUTE_BYTES + 36]),
            Routed(b"main\nwhat follows".to_vec()),
            Routed(b"d\xffb\n".to_vec()),
        ],
        &expect![[r#"
            15 bytes: a route to `db`, with 12 left unread
            76 bytes: a route to `a-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0`, with 12 left unread
            2 bytes: UnexpectedEof: the connection ended before its route's line feed: expected a companion's name and a line feed, with 0 left unread
            100 bytes: InvalidData: the route has no line feed in its first 64 bytes: expected a companion's name and a line feed, with 36 left unread
            17 bytes: InvalidData: the route names no companion: `main` names the runner's own container: give the companion another name, with 12 left unread
            4 bytes: InvalidData: the route names no companion: `d�b` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit, with 0 left unread"#]],
    );
}

/// A TLS identity's digits, as its two variables hold them, and what reading them gives.
struct Identity(&'static str, &'static str);

impl Case for Identity {
    fn outcome(self) -> String {
        let Self(certificate, key) = self;
        match TlsIdentity::from_digits(certificate, key) {
            Ok(identity) => {
                let (certificate_bytes, key_bytes) = (identity.certificate(), identity.key());
                let written = (identity.certificate_digits(), identity.key_digits());
                let alike = written == (certificate.to_owned(), key.to_owned());
                format!(
                    "{identity:?} of {} and {} bytes, written back alike: {alike}",
                    certificate_bytes.len(),
                    key_bytes.len()
                )
            }
            Err(error) => error,
        }
    }
}

#[test]
fn tls_identities() {
    check(
        [
            Identity("3082", "00ff10"),
            Identity("3082", "00ff1"),
            Identity("30 82", "00ff10"),
        ],
        &expect![[r#"
            TlsIdentity(..) of 2 and 3 bytes, written back alike: true
            SANDBOXD_TLS_KEY isn't an even number of lowercase hexadecimal digits: set it to the digits of the identity issued for the companion
            SANDBOXD_TLS_CERTIFICATE isn't an even number of lowercase hexadecimal digits: set it to the digits of the identity issued for the companion"#]],
    );
}

#[test]
fn in_sandbox_contract() {
    let paths =
        pumpkin_subdirs()
            .into_iter()
            .chain([command_stdout(), command_stderr(), command_stdin()]);
    let root = ir::AbsolutePath::try_from("/".to_owned()).unwrap();
    let paths = paths.map(|path| Joined(pumpkin_dir(), path));
    check(
        paths.chain([Joined(root, command_stdin())]),
        &expect![[r#"
            /pumpkin/in
            /pumpkin/out
            /pumpkin/home
            /pumpkin/log
            /pumpkin/log/command.stdout
            /pumpkin/log/command.stderr
            /pumpkin/in/command.stdin
            /in/command.stdin"#]],
    );
    let envs = [
        json!([]),
        json!(["MODE=train"]),
        json!(["MODE=train", "HOME=/workspace"]),
    ];
    check(
        envs.map(CommandEnv),
        &expect![[r#"
        [] runs as ["HOME=/pumpkin/home"]
        ["MODE=train"] runs as ["HOME=/pumpkin/home","MODE=train"]
        ["MODE=train","HOME=/workspace"] runs as ["MODE=train","HOME=/workspace"]"#]],
    );
}

/// The work deadline, each agent's local functions and route, and the final call's input.
struct Parsed(Value);

impl Case for Parsed {
    fn outcome(self) -> String {
        let ir: ir::Workflow = serde_json::from_value(self.0).unwrap();
        let workflow = Workflow::parse(&ir).unwrap();
        let name = |role| workflow.sandbox(role).name.as_str();
        let mut lines = vec![format!("work {:?}", workflow.work_deadline())];
        for agent in workflow.agents() {
            assert_eq!(workflow.agent_by_id(agent.id), agent);
            let role = agent.id.role();
            let jobs: Vec<_> = workflow
                .job_functions_of(role)
                .map(|(id, job)| {
                    assert_eq!(workflow.job_function(id), job);
                    (job.name.as_str(), job.calls.map(std::num::NonZeroU64::get))
                })
                .collect();
            let now: Vec<_> = workflow
                .now_functions_of(role)
                .map(|(_, now)| now.name.as_str())
                .collect();
            let sessions: Vec<_> = workflow
                .sessions()
                .filter(|(_, session)| session.holder.role() == role)
                .map(|(_, session)| session.name.as_str())
                .collect();
            let apis: Vec<_> = workflow
                .model(role)
                .iter()
                .flat_map(|route| route.as_slice())
                .map(|entry| entry.api)
                .collect();
            lines.push(format!(
                "{}: jobs {jobs:?}, now {now:?}, sessions {sessions:?}, route {apis:?}",
                name(role)
            ));
        }
        let final_call = workflow.final_call();
        lines.push(format!(
            "final on {} with {}",
            name(final_call.target.role()),
            serde_json::to_string(&final_call.keywords).unwrap()
        ));
        lines.join("\n")
    }
}

fn agents() -> Value {
    let mut ir = leasing();
    let mut peer = ir["roles"][0].clone();
    peer["name"] = json!("alpha");
    let agent = &mut peer["runtime"]["agent"];
    agent.as_object_mut().unwrap().remove("egress");
    agent["grants"][0]["job"]["calls"] = json!(1);
    ir["roles"].as_array_mut().unwrap().push(peer);
    ir
}

struct GrantHelp(Value);

impl Case for GrantHelp {
    fn outcome(self) -> String {
        let workflow = Workflow::parse(&serde_json::from_value(self.0).unwrap()).unwrap();
        let mut agents = workflow.agents();
        let raw = agents.next().unwrap();
        assert_eq!(raw.stdin.as_deref(), Some("\0{\"raw\":true}\r\n"));
        let agent = agents.next().unwrap();
        let files: Vec<_> = agent
            .files
            .iter()
            .map(|f| (f.path.as_str(), f.mode.bits(), f.content.as_str()))
            .collect();
        assert_eq!(
            files,
            [
                ("/work/.codex/AGENTS.md", 0o640, "Existing instructions."),
                (
                    "/work/.codex/AGENTS.override.md",
                    0o600,
                    "Project overrides."
                ),
            ]
        );
        agent.stdin.clone().unwrap()
    }
}

#[test]
fn grant_help() {
    let mut ir = agents();
    ir["roles"][0]["runtime"]["agent"]["stdin"] = json!("\0{\"raw\":true}\r\n");
    ir["roles"][0]["runtime"]["agent"]["grants"][0]["help"] = json!("A different role's grant.");
    let peer = &mut ir["roles"].as_array_mut().unwrap().last_mut().unwrap()["runtime"]["agent"];
    peer["prepend_grant_help"] = json!(true);
    peer["stdin"] = json!("{\"task\":42}\n");
    peer["files"] = json!([{"path":"/work/.codex/AGENTS.md", "mode":"0640", "content":"Existing instructions."},
        {"path":"/work/.codex/AGENTS.override.md", "mode":"0600", "content":"Project overrides."}]);
    peer["grants"][0]["name"] = json!("score");
    peer["grants"][0]["help"] = json!("Score the source file and return its points.");
    peer["grants"][0]["job"]["keywords"] = json!({"private": "never expose this"});
    peer["grants"][0]["job"]["body"]["arguments"] =
        json!({"draft":{"type":"str"}, "level":{"type":"int","default":2}});
    check(
        [GrantHelp(ir)],
        &expect![[r#"
        Sandbox commands for role alpha
        Work time upper bound: 18000 seconds. Run `sandboxctl ops` for current limits.

        sandboxctl call score [FILE] --arg draft=STR [--arg level=INT] [--wait SECONDS]
        Default for level: 2.
        Score the source file and return its points.
        Payload limit: 4194304 bytes. Timeout: 12000 seconds per call. Call limit: 1. Total call time limit: 12000 seconds.

        sandboxctl call gpu.open [--seconds SECONDS]
        sandboxctl call gpu.run LEASE [--timeout SECONDS] -- COMMAND [ARG ...]
        sandboxctl call gpu.put LEASE LOCAL REMOTE [--replace]
        sandboxctl call gpu.get LEASE REMOTE LOCAL
        sandboxctl call gpu.status LEASE
        sandboxctl call gpu.close LEASE
        Limits: 2 simultaneous leases, 900 seconds per lease, 1048576 bytes per transfer.
        Command limit: 32 (each transfer counts as one).
        Total lease time limit: 1200 seconds.

        sandboxctl call submit [FILE] [--arg finalize=BOOL] [--wait SECONDS]
        Default for finalize: false.
        Payload limit: 4194304 bytes. Returns immediately.

        FILE is a regular file containing the payload. Omit FILE for an empty payload.
        Use --wait SECONDS to wait for the job. A completed job has a returned field. Without --wait, follow the job number with sandboxctl status JOB.

        ---

        Task

        {"task":42}
    "#]],
    );
}

/// A workflow whose agent leases the runner `gpu`. It shows the session's entry in the agent's ops
/// reply, then the lines of its guide about the session.
struct Leasing(Value);

impl Case for Leasing {
    fn outcome(self) -> String {
        let workflow = Workflow::parse(&serde_json::from_value(self.0).unwrap()).unwrap();
        let role = workflow.agents().next().unwrap().id.role();
        let remaining = |_, _: &_| LeaseRemaining {
            instances: 2,
            instance_seconds: 900,
            cumulative_seconds: None,
            commands: None,
        };
        let ops = workflow.ops(role, 0, remaining);
        let session = (ops.grants.iter())
            .find(|grant| matches!(grant, op::Grant::Session(_)))
            .unwrap();
        let guide = ops.guide();
        let about = |line: &&str| line.contains("gpu.") || line.starts_with("Containers");
        let lines: Vec<&str> = guide.lines().filter(about).collect();
        format!("{}\n{}", json!(session), lines.join("\n"))
    }
}

// An agent learns its runner's companions from its ops reply and its guide, which name none for a
// runner without companions.
#[test]
fn session_containers() {
    let two = json!([companion("scheduler", '4'), companion("swe-000", '5')]);
    check(
        [Leasing(leasing()), Leasing(accompanied(two))],
        &expect![[r#"
            {"commands":32,"cumulative_seconds":1200,"instance_seconds":900,"instances":2,"kind":"session","name":"gpu","remaining":{"commands":null,"cumulative_seconds":null,"instance_seconds":900,"instances":2},"transfer_bytes":1048576}
            sandboxctl call gpu.open [--seconds SECONDS]
            sandboxctl call gpu.run LEASE [--timeout SECONDS] -- COMMAND [ARG ...]
            sandboxctl call gpu.put LEASE LOCAL REMOTE [--replace]
            sandboxctl call gpu.get LEASE REMOTE LOCAL
            sandboxctl call gpu.status LEASE
            sandboxctl call gpu.close LEASE
            {"commands":32,"companions":["scheduler","swe-000"],"cumulative_seconds":1200,"instance_seconds":900,"instances":2,"kind":"session","name":"gpu","remaining":{"commands":null,"cumulative_seconds":null,"instance_seconds":900,"instances":2},"transfer_bytes":1048576}
            sandboxctl call gpu.open [--seconds SECONDS]
            sandboxctl call gpu.run LEASE [--container NAME] [--timeout SECONDS] -- COMMAND [ARG ...]
            sandboxctl call gpu.put LEASE LOCAL REMOTE [--container NAME] [--replace]
            sandboxctl call gpu.get LEASE REMOTE LOCAL [--container NAME]
            sandboxctl call gpu.status LEASE
            sandboxctl call gpu.close LEASE
            Containers: main (the default), scheduler, swe-000. One command or transfer runs at a time across them."#]],
    );
}

#[test]
fn ops_frame_bound() {
    // JSON writes each NUL as `\u0000`, 6 bytes, so this many fill a frame's message by themselves.
    let ir = fixture_with(
        "/roles/0/runtime/agent/grants/0/help",
        json!("\0".repeat(frame::MAX_MESSAGE_BYTES / 6)),
    );
    check(
        [ir],
        &expect![[r#"
            error: the role's ops reply cannot be sent: the message is 65968 bytes: a frame's message holds at most 65536: shorten its public grant interface
              --> roles[0]"#]],
    );
}

#[test]
fn parsed() {
    check(
        [
            Parsed(workflow()),
            Parsed(fixture_with("/final/keywords", json!({ "mode": "final" }))),
            Parsed(leasing()),
            Parsed(agents()),
        ],
        &expect![[r#"
            work 18000s
            agent: jobs [("train", Some(100))], now ["submit"], sessions [], route [Responses]
            final on final_judge with {}
            work 18000s
            agent: jobs [("train", Some(100))], now ["submit"], sessions [], route [Responses]
            final on final_judge with {"mode":"final"}
            work 18000s
            agent: jobs [("train", Some(100))], now ["submit"], sessions ["gpu"], route [Responses]
            final on final_judge with {}
            work 18000s
            agent: jobs [("train", Some(100))], now ["submit"], sessions ["gpu"], route [Responses]
            alpha: jobs [("train", Some(1))], now ["submit"], sessions ["gpu"], route []
            final on final_judge with {}"#]],
    );
}

#[test]
fn checked_values() {
    let agent = "/roles/0";
    let command = "/roles/0/runtime/agent/command";
    let route = "/roles/0/runtime/agent/egress/model";
    let entry = &workflow()["roles"][0]["runtime"]["agent"]["egress"]["model"][0];
    check(
        [
            fixture_with("/name", json!("example task")),
            fixture_with(&format!("{agent}/name"), json!("Agent")),
            fixture_with(&format!("{agent}/name"), json!("bad\nname")),
            fixture_with(&format!("{agent}/name"), json!("../escaped")),
            fixture_with(&format!("{agent}/image"), json!(format!("sha256:{HEX}"))),
            fixture_with(&format!("{agent}/image"), json!("ubuntu:24.04")),
            fixture_with(
                &format!("{agent}/image"),
                json!(format!("ubuntu@sha256:{HEX}")),
            ),
            fixture_with(&format!("{command}/cwd"), json!("workspace")),
            fixture_with(&format!("{command}/cwd"), json!("/workspace/")),
            fixture_with(&format!("{command}/argv"), json!([])),
            fixture_with(&format!("{command}/env"), json!(["MODE"])),
            fixture_with(&format!("{command}/env"), json!(["1ST=value"])),
            fixture_with(
                &format!("{command}/env"),
                json!(["MODE=train", "MODE=eval"]),
            ),
            fixture_with(&format!("{route}/0/models"), json!([])),
            fixture_with(
                &format!("{route}/0/models"),
                json!(["gpt-6-astra", "gpt-6-astra"]),
            ),
            fixture_with(route, json!([])),
            fixture_with(route, json!([entry, entry])),
            fixture_with("/final/payload_max_bytes", json!(MAX_OP_PAYLOAD_BYTES + 1)),
            fixture_with("/final/payload_max_bytes", json!(MAX_OP_PAYLOAD_BYTES)),
        ]
        .into_iter()
        .map(serde_json::from_value),
        &expect![[r#"
            `example task` is not a valid workflow name: use 1 to 128 characters from A-Z, a-z, 0-9, `.`, `_`, `-` and `/`
            `Agent` is not a valid name: use 1 to 64 characters from a-z, 0-9, `_` and `-`, starting with a letter
            `bad\nname` is not a valid name: use 1 to 64 characters from a-z, 0-9, `_` and `-`, starting with a letter
            `../escaped` is not a valid name: use 1 to 64 characters from a-z, 0-9, `_` and `-`, starting with a letter
            parsed
            `ubuntu:24.04` is not an image's manifest digest: name the image by that digest alone, `sha256:` and 64 lowercase hexadecimal digits
            `ubuntu@sha256:0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef` is not an image's manifest digest: name the image by that digest alone, `sha256:` and 64 lowercase hexadecimal digits
            `workspace` is not a normalized absolute path: start with `/`, and use no empty, `.` or `..` components and no NUL byte
            `/workspace/` is not a normalized absolute path: start with `/`, and use no empty, `.` or `..` components and no NUL byte
            the command is empty: it needs a program
            `MODE` is not an environment entry: write `NAME=value`
            `1ST` is not a valid environment variable name: use A-Z, a-z, 0-9 and `_`, not starting with a digit
            `MODE` is set more than once: set each name once
            no models: a model route allows at least one
            `gpt-6-astra` is listed more than once: list each model once
            no APIs: a model route has an entry for one at least
            `gpt-6-astra` is in more than one `responses` entry: list each model in one entry for its API
            error: the final call's `payload_max_bytes` is 67108865, over the op payload limit of 67108864: give at most that
              --> final.payload_max_bytes
            parsed"#]],
    );
}

#[test]
#[expect(
    clippy::too_many_lines,
    reason = "most of it is the cases and their snapshot"
)]
fn header_names() {
    let entry = "/roles/0/runtime/agent/egress/model/0";
    let listed =
        |list: &str, names: &[&str]| fixture_with(&format!("{entry}/{list}"), json!(names));
    let refused = [
        "authorization",
        "proxy-authorization",
        "x-api-key",
        "api-key",
        "x-goog-api-key",
        "x-goog-user-project",
        "x-goog-iam-authorization-token",
        "ocp-apim-subscription-key",
        "cookie",
        "set-cookie",
        "openai-organization",
        "openai-project",
        "anthropic-organization-id",
        "anthropic-workspace-id",
        "anthropic-user-profile-id",
        "x-amz-security-token",
        "x-amz-date",
        "host",
        "content-length",
        "transfer-encoding",
        "connection",
        "keep-alive",
        "proxy-connection",
        "te",
        "trailer",
        "upgrade",
        "proxy-authenticate",
        "accept-encoding",
        "content-encoding",
    ];
    let mut cases = vec![
        listed(
            "request_headers",
            &["x-codex-window-id", "x-amzn-trace-id", "a0!#$%&'*+-.^_`|~"],
        ),
        listed("request_headers", &[&"x".repeat(64)]),
        listed("request_headers", &[&"x".repeat(65)]),
        listed("request_headers", &[""]),
        listed("request_headers", &["X-Codex-Window-Id"]),
        listed("request_headers", &["x-codex window"]),
        listed("response_headers", &["x-codex:primary"]),
    ];
    cases.extend(refused.map(|name| listed("request_headers", &[name])));
    cases.push(listed("response_headers", &["set-cookie"]));
    check(
        cases,
        &expect![[r#"
            parsed
            parsed
            `xxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxxx` is not a header name: use 1 to 64 characters from a-z, 0-9 and ``!#$%&'*+-.^_`|~``
            `` is not a header name: use 1 to 64 characters from a-z, 0-9 and ``!#$%&'*+-.^_`|~``
            `X-Codex-Window-Id` is not a header name: use 1 to 64 characters from a-z, 0-9 and ``!#$%&'*+-.^_`|~``
            `x-codex window` is not a header name: use 1 to 64 characters from a-z, 0-9 and ``!#$%&'*+-.^_`|~``
            `x-codex:primary` is not a header name: use 1 to 64 characters from a-z, 0-9 and ``!#$%&'*+-.^_`|~``
            `authorization` carries a credential or picks an account, which are the host's alone: list another header
            `proxy-authorization` carries a credential or picks an account, which are the host's alone: list another header
            `x-api-key` carries a credential or picks an account, which are the host's alone: list another header
            `api-key` carries a credential or picks an account, which are the host's alone: list another header
            `x-goog-api-key` carries a credential or picks an account, which are the host's alone: list another header
            `x-goog-user-project` carries a credential or picks an account, which are the host's alone: list another header
            `x-goog-iam-authorization-token` carries a credential or picks an account, which are the host's alone: list another header
            `ocp-apim-subscription-key` carries a credential or picks an account, which are the host's alone: list another header
            `cookie` carries a credential or picks an account, which are the host's alone: list another header
            `set-cookie` carries a credential or picks an account, which are the host's alone: list another header
            `openai-organization` carries a credential or picks an account, which are the host's alone: list another header
            `openai-project` carries a credential or picks an account, which are the host's alone: list another header
            `anthropic-organization-id` carries a credential or picks an account, which are the host's alone: list another header
            `anthropic-workspace-id` picks the workspace that the request runs and is billed in, which is the host's alone: list another header
            `anthropic-user-profile-id` attributes the request to a user profile, on whose behalf it acts, which is the host's alone: list another header
            `x-amz-security-token` signs the request or carries a session's token, which are the host's alone: list another header
            `x-amz-date` signs the request or carries a session's token, which are the host's alone: list another header
            `host` frames the message on one hop, which the route does for each: list another header
            `content-length` frames the message on one hop, which the route does for each: list another header
            `transfer-encoding` frames the message on one hop, which the route does for each: list another header
            `connection` frames the message on one hop, which the route does for each: list another header
            `keep-alive` frames the message on one hop, which the route does for each: list another header
            `proxy-connection` frames the message on one hop, which the route does for each: list another header
            `te` frames the message on one hop, which the route does for each: list another header
            `trailer` frames the message on one hop, which the route does for each: list another header
            `upgrade` frames the message on one hop, which the route does for each: list another header
            `proxy-authenticate` frames the message on one hop, which the route does for each: list another header
            `accept-encoding` sets the body's coding, which the route keeps to `identity`: list another header
            `content-encoding` sets the body's coding, which the route keeps to `identity`: list another header
            `set-cookie` carries a credential or picks an account, which are the host's alone: list another header"#]],
    );
}

#[test]
fn needs_values() {
    let needs = "/roles/0/needs";
    let gpu = |count: u32, model: &str| json!({ "count": count, "model": model });
    let every = json!({
        "cpu_millis": 4000,
        "memory_bytes": 17_179_869_184_u64,
        "gpu": gpu(1, "NVIDIA H100 80GB HBM3"),
        "cpu_features": ["avx512bw", "avx512dq", "avx512f"],
        "cpu_model": XEON,
    });
    check(
        [
            fixture_with(needs, every),
            fixture_with(&format!("{needs}/gpu"), gpu(1, "")),
            fixture_with(&format!("{needs}/cpu_features"), json!(["AVX512F"])),
            fixture_with(&format!("{needs}/cpu_features"), json!([""])),
            fixture_with(&format!("{needs}/cpu_model"), json!("")),
            fixture_with(&format!("{needs}/cpu_model"), json!("Xeon\n")),
            fixture_with(&format!("{needs}/disk_bytes"), json!(1u64 << 37)),
        ],
        &expect![[r#"
            parsed
            `` is not a GPU's model: use one as `nvidia-smi` names it, such as `NVIDIA H100 80GB HBM3`
            `AVX512F` is not a CPU's flag: use one as `/proc/cpuinfo` names it, such as `avx512f`
            `` is not a CPU's flag: use one as `/proc/cpuinfo` names it, such as `avx512f`
            `` is not a CPU's model: use one as `/proc/cpuinfo` names it, such as `AMD EPYC 7R13 Processor`
            `Xeon\n` is not a CPU's model: use one as `/proc/cpuinfo` names it, such as `AMD EPYC 7R13 Processor`
            unknown field `disk_bytes`, expected one of `cpu_millis`, `memory_bytes`, `gpu`, `cpu_features`, `cpu_model`"#]],
    );
}

/// A name for a runner's companion, which it is, or why it isn't.
struct CompanionNamed(String);

impl Case for CompanionNamed {
    fn outcome(self) -> String {
        match ir::CompanionName::try_from(self.0) {
            Ok(name) => format!("`{name}` names a companion"),
            Err(error) => error,
        }
    }
}

#[test]
fn companion_names() {
    let longest = format!("a{}", "-0".repeat(31));
    let names = [
        "a",
        "swe-000-candidate",
        &longest,
        &format!("{longest}0"),
        "",
        "0scheduler",
        "scheduler-",
        "Scheduler",
        "swe_000",
        "main",
        "localhost",
    ];
    check(
        names.map(|name| CompanionNamed(name.to_owned())),
        &expect![[r#"
            `a` names a companion
            `swe-000-candidate` names a companion
            `a-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0` names a companion
            `a-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-0-00` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit
            `` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit
            `0scheduler` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit
            `scheduler-` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit
            `Scheduler` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit
            `swe_000` is not a companion's name: use 1 to 63 characters from a-z, 0-9 and `-`, starting with a letter and ending with a letter or a digit
            `main` names the runner's own container: give the companion another name
            `localhost` names each container's own loopback address, so no other container reaches the companion by it: give the companion another name"#]],
    );
}

#[test]
fn agent_files() {
    let agent = "/roles/0/runtime/agent";
    let dir = |path: &str| json!({ "path": path, "mode": "0755" });
    let file = |path: &str| json!({ "path": path, "mode": "0644", "content": "" });
    let mut broken = workflow();
    let runtime = &mut broken["roles"][0]["runtime"]["agent"];
    runtime["dirs"] = json!([
        dir("/workspace/a"),
        dir("/workspace/a"),
        dir("/workspace/b/d")
    ]);
    runtime["files"] = json!([file("/workspace/a"), file("/workspace/b")]);
    let path = format!("{agent}/files/0/path");
    check(
        [
            fixture_with(&format!("{agent}/dirs/0/mode"), json!("0777")),
            fixture_with(&format!("{agent}/dirs/0/mode"), json!("0800")),
            fixture_with(&format!("{agent}/dirs/0/mode"), json!("4755")),
            fixture_with(&format!("{agent}/dirs/0/mode"), json!("755")),
            fixture_with(&path, json!("/pumpkinx/config.toml")),
            fixture_with(&path, json!("/")),
            fixture_with(&path, json!("/pumpkin/in/command.stdin")),
            fixture_with(&path, json!("/.pumpkin/bin/sandboxctl")),
            fixture_with(&path, json!("/harness")),
            fixture_with(&path, json!("/harness/codex/config.toml")),
            broken,
        ],
        &expect![[r#"
            parsed
            `0800` is not a mode: write `0` and three octal digits, such as `0644`
            `4755` is not a mode: write `0` and three octal digits, such as `0644`
            `755` is not a mode: write `0` and three octal digits, such as `0644`
            parsed
            `/` holds the whole sandbox: name a path below it
            `/pumpkin/in/command.stdin` is in `/pumpkin`, which holds Pumpkin's own files: name a path outside it
            `/.pumpkin/bin/sandboxctl` is in `/.pumpkin`, which holds Pumpkin's own files: name a path outside it
            parsed
            parsed
            error: `/workspace/a` is also the path of /roles/0/runtime/agent/dirs/0: put each path once
              --> roles[0].runtime.agent.dirs[1].path
            error: `/workspace/b/d` is below `/workspace/b`, the file at /roles/0/runtime/agent/files/1: put it in a directory
              --> roles[0].runtime.agent.dirs[2].path
            error: `/workspace/a` is also the path of /roles/0/runtime/agent/dirs/0: put each path once
              --> roles[0].runtime.agent.files[0].path"#]],
    );
}

fn asset_file(path: &str, digit: char) -> Value {
    json!({
        "path": path, "url": format!("https://example.com/{digit}"), "size": 963,
        "sha256": format!("sha256:{}", digit.to_string().repeat(64)),
    })
}

fn holding(path: &str, files: Value) -> Value {
    let mut asset = json!({ "path": path });
    asset["files"] = files;
    fixture_with("/roles/1/assets", json!([asset]))
}

#[test]
fn asset_values() {
    let one = || json!([asset_file("config.json", 'a')]);
    let at_url = |url: &str| {
        let mut file = asset_file("a", 'a');
        file["url"] = json!(url);
        holding("/opt/model", json!([file]))
    };
    let many = |count: usize| {
        let files = (0..count).map(|index| asset_file(&index.to_string(), 'a'));
        holding("/opt/model", files.collect())
    };
    check(
        [
            holding(
                "/opt/model",
                json!([
                    asset_file("config.json", 'a'),
                    asset_file("shards/1.bin", 'b')
                ]),
            ),
            holding("/usr", one()),
            holding("/pumpkin/model", one()),
            holding("/dev/shm", one()),
            holding("/proc", one()),
            holding("/sys/fs/model", one()),
            holding("/opt/model", json!([])),
            many(100_001),
            holding("/opt/model", json!([asset_file("a\nb", 'a')])),
            holding(
                "/opt/model",
                json!([asset_file("a", 'a'), asset_file("a", 'b')]),
            ),
            holding(
                "/opt/model",
                json!([asset_file("a", 'a'), asset_file("a/b", 'b')]),
            ),
            at_url("http://example.com/a"),
            at_url("https://user:secret@example.com/a"),
            at_url("https://example.com/a b"),
            at_url("https:///a"),
            at_url(&format!("https://example.com/{}", "a".repeat(7981))),
        ],
        &expect![[r#"
            parsed
            parsed
            `/pumpkin/model` is in `/pumpkin`, which holds Pumpkin's own files: name a path outside it
            `/dev/shm` is in `/dev`, which holds the sandbox's devices: hold the asset outside it
            `/proc` is in `/proc`, which the sandbox's kernel serves: hold the asset outside it
            `/sys/fs/model` is in `/sys`, which the sandbox's kernel serves: hold the asset outside it
            the asset holds no file: give one at least
            the asset holds 100001 files: give at most 100000
            `a\nb` holds a newline: give the file a path without one
            `a` is the path of more than one file: give each file a path of its own
            `a/b` is below `a`, which is a file of the asset: put it in a directory
            `http://example.com/a` isn't an `https://` URL: give an `https://` URL with a host, no user, no whitespace and at most 8000 bytes
            `https://user:secret@example.com/a` names a user: give an `https://` URL with a host, no user, no whitespace and at most 8000 bytes
            `https://example.com/a b` holds whitespace or a control character: give an `https://` URL with a host, no user, no whitespace and at most 8000 bytes
            `https:///a` names no host: give an `https://` URL with a host, no user, no whitespace and at most 8000 bytes
            `https://example.com/aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa…` is 8001 bytes long: give an `https://` URL with a host, no user, no whitespace and at most 8000 bytes"#]],
    );
}

#[test]
fn asset_paths() {
    let assets = |assets: Value| fixture_with("/roles/0/assets", assets);
    let asset =
        |path: &str, digit: char| json!({ "path": path, "files": [asset_file("a", digit)] });
    check(
        [
            assets(json!([asset("/opt/a", 'a'), asset("/opt/b", 'b')])),
            assets(json!([asset("/opt/a", 'a'), asset("/opt/a", 'b')])),
            assets(json!([asset("/opt/a", 'a'), asset("/opt/a/b", 'b')])),
            assets(json!([asset("/opt/a/b", 'a'), asset("/opt/a", 'b')])),
            assets(json!([
                asset("/workspace/.tmp", 'a'),
                asset("/workspace/.codex/x", 'a')
            ])),
            assets(json!([asset("/workspace", 'a')])),
        ],
        &expect![[r#"
            parsed
            error: `/opt/a` is also the path of /roles/0/assets/0: hold an asset at each path once
              --> roles[0].assets[1].path
            error: `/opt/a/b` is below `/opt/a`, the path of /roles/0/assets/0: hold each asset outside the others
              --> roles[0].assets[1].path
            error: `/opt/a` holds `/opt/a/b`, the path of /roles/0/assets/0: hold each asset outside the others
              --> roles[0].assets[1].path
            error: `/workspace/.tmp` is where the role holds an asset read-only: put it outside every asset
              --> roles[0].runtime.agent.dirs[1].path
            error: `/workspace/.codex` is below `/workspace`, where the role holds an asset read-only: put it outside every asset
              --> roles[0].runtime.agent.dirs[0].path
            error: `/workspace/.tmp` is below `/workspace`, where the role holds an asset read-only: put it outside every asset
              --> roles[0].runtime.agent.dirs[1].path
            error: `/workspace/.codex/config.toml` is below `/workspace`, where the role holds an asset read-only: put it outside every asset
              --> roles[0].runtime.agent.files[0].path"#]],
    );
}

#[test]
fn broken_references() {
    let mut ir = workflow();
    let trainer = ir["roles"][1].clone();
    ir["roles"].as_array_mut().unwrap().push(trainer);
    let grants = &mut ir["roles"][0]["runtime"]["agent"]["grants"];
    let train = grants[0].clone();
    grants.as_array_mut().unwrap().push(train);
    grants[0]["job"]["target"] = json!("ghost");
    ir["final"]["target"] = json!("agent");
    check(
        [ir],
        &expect![[r#"
            error: `trainer` also names /roles/1: give each a unique name
              --> roles[3].name
            error: `train` also names /roles/0/runtime/agent/grants/0: give each a unique name
              --> roles[0].runtime.agent.grants[2].name
            error: no role is named `ghost`: name one listed in `roles`
              --> roles[0].runtime.agent.grants[0].job.target
            error: `agent` is an agent: name a target as the final call's target
              --> final.target
            error: `final_judge` is a target that no job function or final call names: name it from one
              --> roles[2]
            error: `trainer` is a target that no job function or final call names: name it from one
              --> roles[3]"#]],
    );
}

#[test]
fn grant_forms() {
    let with = |change: fn(&mut Value)| {
        let mut ir = workflow();
        change(&mut ir["roles"][0]["runtime"]["agent"]["grants"][0]);
        ir
    };
    check(
        [
            with(|grant| grant["now"] = json!({})),
            with(|grant| *grant = json!({ "name": "train" })),
            with(|grant| {
                grant.as_object_mut().unwrap().remove("name");
            }),
            fixture_with("/final/body/arguments", json!({ "level": { "int": {} } })),
        ],
        &expect![[r#"
            `now` follows `job`, the function's kind: give a grant its `name` and one function
            the grant gives no function: give one, under its kind's key
            missing field `name`
            unknown field `arguments`, expected `file` or `def`"#]],
    );
}

/// [`workflow`] with a runner, `gpu`, of an image of its own, that the agent leases under grant
/// `gpu`, before its now function.
fn leasing() -> Value {
    let mut ir = workflow();
    let mut runner = ir["roles"][1].clone();
    runner["name"] = json!("gpu");
    runner["image"] = json!(format!("sha256:{}", "3".repeat(64)));
    runner["runtime"] = json!({ "runner": { "cwd": "/work", "env": ["CUDA=1"] } });
    ir["roles"].as_array_mut().unwrap().push(runner);
    let grant = json!({ "name": "gpu", "session": {
        "runner": "gpu", "instances": 2, "instance_seconds": 900,
        "cumulative_seconds": 1200, "commands": 32, "transfer_bytes": 1_048_576,
    } });
    ir["roles"][0]["runtime"]["agent"]["grants"]
        .as_array_mut()
        .unwrap()
        .insert(1, grant);
    ir
}

// A now function named `name`, of a body in the entry file.
fn now(name: &str) -> Value {
    json!({ "name": name, "now": {
        "body": { "file": "//task.star", "def": "submit" }, "payload_max_bytes": 4096,
    } })
}

#[test]
fn broken_leases() {
    let mut judged = leasing();
    judged["roles"][0]["runtime"]["agent"]["grants"][1]["session"]["runner"] = json!("final_judge");
    let mut twice = leasing();
    let mut again = twice["roles"][0]["runtime"]["agent"]["grants"][1].clone();
    again["name"] = json!("again");
    twice["roles"][0]["runtime"]["agent"]["grants"]
        .as_array_mut()
        .unwrap()
        .push(again);
    let mut unleased = leasing();
    unleased["roles"][0]["runtime"]["agent"]["grants"]
        .as_array_mut()
        .unwrap()
        .remove(1);
    let mut target_image = leasing();
    target_image["roles"][3]["image"] = target_image["roles"][2]["image"].clone();
    let mut ghost = leasing();
    ghost["roles"][0]["runtime"]["agent"]["grants"][1]["session"]["runner"] = json!("ghost");
    let mut final_on_runner = leasing();
    final_on_runner["final"]["target"] = json!("gpu");
    let mut agent = leasing();
    agent["roles"][0]["runtime"]["agent"]["grants"][1]["session"]["runner"] = json!("agent");
    let mut huge = leasing();
    huge["roles"][0]["runtime"]["agent"]["grants"][1]["session"]["transfer_bytes"] =
        json!(MAX_TRANSFER_BYTES + 1);
    let mut most = leasing();
    most["roles"][0]["runtime"]["agent"]["grants"][1]["session"]["transfer_bytes"] =
        json!(MAX_TRANSFER_BYTES);
    check(
        [
            leasing(),
            judged,
            twice,
            unleased,
            target_image,
            ghost,
            final_on_runner,
            agent,
            huge,
            most,
        ],
        &expect![[r#"
            parsed
            error: `final_judge` is a target: name a runner
              --> roles[0].runtime.agent.grants[1].session.runner
            error: `gpu` is a runner that no session names: name it from one
              --> roles[3]
            error: `gpu` is named by `agent`'s session `gpu` and `agent`'s `again`: name each runner from one session
              --> roles[0].runtime.agent.grants[3].session.runner
            error: `gpu` is a runner that no session names: name it from one
              --> roles[3]
            error: `gpu` runs target `trainer`'s image, sha256:2222222222222222222222222222222222222222222222222222222222222222: give the runner an image no target has
              --> roles[0].runtime.agent.grants[1].session.runner
            error: no role is named `ghost`: name one listed in `roles`
              --> roles[0].runtime.agent.grants[1].session.runner
            error: `gpu` is a runner that no session names: name it from one
              --> roles[3]
            error: `gpu` is a runner: name a target as the final call's target
              --> final.target
            error: `final_judge` is a target that no job function or final call names: name it from one
              --> roles[2]
            error: `agent` is an agent: name a runner
              --> roles[0].runtime.agent.grants[1].session.runner
            error: `gpu` is a runner that no session names: name it from one
              --> roles[3]
            error: `gpu`'s `transfer_bytes` is 1073741825, over the transfer limit of 1073741824: give at most that
              --> roles[0].runtime.agent.grants[1].session.transfer_bytes
            parsed"#]],
    );
}

#[test]
fn sandbox_counts() {
    let instances = "/roles/0/runtime/agent/grants/1/session/instances";
    let mut most = leasing();
    *most.pointer_mut(instances).unwrap() = json!(u32::MAX);
    let mut two = most.clone();
    let mut second = two["roles"][0].clone();
    second["name"] = json!("second");
    second["runtime"]["agent"]["grants"] =
        json!([two["roles"][0]["runtime"]["agent"]["grants"][1]]);
    two["roles"].as_array_mut().unwrap().push(second);
    let mut shared = target_holding();
    shared["roles"][4]["runtime"]["target"]["sessions"][0]["session"]["instances"] =
        json!(1_u32 << 31);
    let grants = shared["roles"][0]["runtime"]["agent"]["grants"].clone();
    let mut caller = shared["roles"][0].clone();
    caller["name"] = json!("caller");
    caller["runtime"]["agent"]["grants"] = json!([grants.as_array().unwrap().last()]);
    shared["roles"].as_array_mut().unwrap().push(caller);
    check(
        [most, two, shared],
        &expect![[r#"
        parsed
        error: role `gpu` needs more than 4294967295 simultaneous sandboxes: ask for fewer in the grants that name it
          --> roles[3]
        error: role `box` needs more than 4294967295 simultaneous sandboxes: ask for fewer in the grants that name it
          --> roles[5]"#]],
    );
}

/// [`leasing`]'s workflow, its runner `gpu` with `companions`.
fn accompanied(companions: Value) -> Value {
    let mut ir = leasing();
    ir["roles"][3]["runtime"]["runner"]["companions"] = companions;
    ir
}

/// A companion named `name`, of the image whose digest repeats `digit`.
fn companion(name: &str, digit: char) -> Value {
    json!({
        "name": name, "image": format!("sha256:{}", digit.to_string().repeat(64)),
        "user": { "uid": 65532, "gid": 65532 }, "cwd": "/testbed", "env": ["PORT=8001"],
    })
}

#[test]
fn companions() {
    let two = json!([
        companion("scheduler", '4'),
        companion("swe-000-candidate", '5')
    ]);
    let mut commanded = companion("scheduler", '4');
    commanded["command"] = json!(["serve"]);
    let mut target_leased = target_leasing();
    target_leased["roles"][4]["runtime"]["runner"]["companions"] = json!([companion("judge", '2')]);
    check(
        [
            accompanied(two.clone()),
            accompanied(json!([
                companion("scheduler", '4'),
                companion("scheduler", '5')
            ])),
            accompanied(json!([commanded])),
            accompanied(json!([
                companion("scheduler", '4'),
                companion("scorer", '2'),
                companion("judge", '2')
            ])),
            target_leased,
        ],
        &expect![[r#"
            parsed
            error: `scheduler` also names /roles/3/runtime/runner/companions/0: give each a unique name
              --> roles[3].runtime.runner.companions[1].name
            unknown field `command`, expected one of `name`, `image`, `user`, `cwd`, `env`
            error: `gpu`'s companion `scorer` runs target `trainer`'s image, sha256:2222222222222222222222222222222222222222222222222222222222222222: give the companion an image no target has
              --> roles[0].runtime.agent.grants[1].session.runner
            error: `gpu`'s companion `judge` runs target `trainer`'s image, sha256:2222222222222222222222222222222222222222222222222222222222222222: give the companion an image no target has
              --> roles[0].runtime.agent.grants[1].session.runner
            parsed"#]],
    );
}

/// [`accompanied`]'s runner with so many companions and the needs given, placed on the classes
/// offered. It shows where the runner is placed, or why it can't be.
struct Accompanying {
    needs: Value,
    companions: usize,
    offered: BTreeMap<ir::Name, BTreeMap<ir::Name, Class>>,
}

impl Case for Accompanying {
    fn outcome(self) -> String {
        let companions = (0..self.companions).map(|index| companion(&format!("c{index}"), '4'));
        let mut ir = accompanied(companions.collect());
        ir["roles"][3]["needs"] = self.needs.clone();
        let at = Holding {
            ir,
            role: 3,
            offered: self.offered,
        }
        .outcome();
        format!("{} with {}: {at}", self.needs, self.companions)
    }
}

/// [`offered`], and on `modal`, `cpu`: a class without GPUs, of 1 CPU and more memory than
/// `aws`'s smallest, that holds companions.
fn with_cpu() -> BTreeMap<ir::Name, BTreeMap<ir::Name, Class>> {
    let mut offered = offered();
    let mut cpu = offered[&valid::<ir::Name>("gpus")][&valid::<ir::Name>("h100")].clone();
    cpu.offers.gpu = None;
    cpu.offers.cpu_millis = NonZeroU64::new(1000).unwrap();
    offered.insert(valid("modal"), BTreeMap::from([(valid("cpu"), cpu)]));
    offered
}

/// [`offered`], with no class that offers companions.
fn unoffered() -> BTreeMap<ir::Name, BTreeMap<ir::Name, Class>> {
    let mut offered = offered();
    for class in offered.values_mut().flat_map(BTreeMap::values_mut) {
        class.offers.companions = false;
    }
    offered
}

#[test]
fn placed_companions() {
    let needs = |cpu_millis: u64, memory_mib: u64, gpus: u32| {
        let mut needs = json!({ "cpu_millis": cpu_millis, "memory_bytes": memory_mib << 20 });
        if gpus > 0 {
            needs["gpu"] = json!({ "count": gpus, "model": "NVIDIA H100 80GB HBM3" });
        }
        needs
    };
    let on = |needs: Value, companions: usize| Accompanying {
        needs,
        companions,
        offered: offered(),
    };
    let on_cpu = |needs: Value, companions: usize| Accompanying {
        offered: with_cpu(),
        ..on(needs, companions)
    };
    let on_unoffered = |needs: Value, companions: usize| Accompanying {
        offered: unoffered(),
        ..on(needs, companions)
    };
    check(
        [
            on(needs(500, 1024, 1), 15),
            on(needs(500, 1024, 0), 1),
            on_cpu(needs(500, 1024, 0), 1),
            on_unoffered(needs(500, 1024, 1), 1),
            Accompanying {
                offered: BTreeMap::new(),
                ..on(needs(500, 1024, 1), 1)
            },
        ],
        &expect![[r#"
            {"cpu_millis":500,"gpu":{"count":1,"model":"NVIDIA H100 80GB HBM3"},"memory_bytes":1073741824} with 15: `gpus` `h100`
            {"cpu_millis":500,"memory_bytes":1073741824} with 1: error: role `gpu` declares companions, and no class that fits its needs offers them
              --> roles[3].runtime.runner.companions: 1 companion
              = help: declare none,
                      or change its needs to fit a class that offers them
            {"cpu_millis":500,"memory_bytes":1073741824} with 1: `modal` `cpu`
            {"cpu_millis":500,"gpu":{"count":1,"model":"NVIDIA H100 80GB HBM3"},"memory_bytes":1073741824} with 1: error: role `gpu` declares companions, and no class of sandbox offers them
              --> roles[3].runtime.runner.companions: 1 companion
              = help: declare none,
                      or run it where a class offers them
            {"cpu_millis":500,"gpu":{"count":1,"model":"NVIDIA H100 80GB HBM3"},"memory_bytes":1073741824} with 1: error: role `agent` fits no class of sandbox
              --> roles[0].needs: 8 CPUs, 32.0 GiB
              = no class is offered
              = help: add a class with at least 8 CPUs and 32.0 GiB
            error: role `trainer` fits no class of sandbox
              --> roles[1].needs: 8 CPUs, 2.0 GiB
              = no class is offered
              = help: add a class with at least 8 CPUs and 2.0 GiB
            error: role `final_judge` fits no class of sandbox
              --> roles[2].needs: 8 CPUs, 2.0 GiB
              = no class is offered
              = help: add a class with at least 8 CPUs and 2.0 GiB
            error: role `gpu` fits no class of sandbox
              --> roles[3].needs: 0.5 CPUs, 1.0 GiB, 1 × `NVIDIA H100 80GB HBM3`
              = no class is offered
              = help: add a class with 1 × `NVIDIA H100 80GB HBM3`, and at least 0.5 CPUs and 1.0 GiB"#]],
    );
}

struct Holding {
    ir: Value,
    role: usize,
    offered: BTreeMap<ir::Name, BTreeMap<ir::Name, Class>>,
}

impl Case for Holding {
    fn outcome(self) -> String {
        let ir = serde_json::from_value::<ir::Workflow>(self.ir).unwrap();
        let placed = Workflow::parse(&ir)
            .unwrap()
            .place(self.offered, |classes| classes);
        match placed {
            Ok((placed, _)) => {
                let (role, _) = placed.workflow().roles().nth(self.role).unwrap();
                let placement = placed.placement(role);
                format!("`{}` `{}`", placement.provider, placement.class)
            }
            Err(errors) => errors.to_string(),
        }
    }
}

fn holding_assets(
    mut offered: BTreeMap<ir::Name, BTreeMap<ir::Name, Class>>,
    classes: &[(&str, &str)],
) -> BTreeMap<ir::Name, BTreeMap<ir::Name, Class>> {
    for (provider, class) in classes {
        let class = offered
            .get_mut(&valid::<ir::Name>(provider))
            .and_then(|classes| classes.get_mut(&valid::<ir::Name>(class)))
            .unwrap();
        class.offers.assets = true;
    }
    offered
}

#[test]
fn placed_assets() {
    let asset = |path: &str| json!({ "path": path, "files": [asset_file("config.json", 'a')] });
    let trainer = || holding("/opt/model", json!([asset_file("config.json", 'a')]));
    let mut runner = accompanied(json!([companion("scheduler", '4')]));
    runner["roles"][3]["assets"] = json!([asset("/opt/a"), asset("/opt/b")]);
    runner["roles"][3]["needs"] = json!({ "cpu_millis": 500, "memory_bytes": 1 << 30 });
    let on = |ir: Value, role: usize, offered| Holding { ir, role, offered };
    check(
        [
            on(trainer(), 1, holding_assets(offered(), &[("aws", "judge")])),
            on(trainer(), 1, holding_assets(offered(), &[("gpus", "h100")])),
            on(trainer(), 1, offered()),
            on(runner, 3, holding_assets(with_cpu(), &[("aws", "judge")])),
        ],
        &expect![[r#"
            `aws` `judge`
            error: role `trainer` declares assets, and no class that fits its needs holds them
              --> roles[1].assets: 1 asset at `/opt/model`
              = help: declare none,
                      or change its needs to fit a class that holds them
            error: role `trainer` declares assets, and no class of sandbox holds them
              --> roles[1].assets: 1 asset at `/opt/model`
              = help: declare none,
                      or run it where a class holds them
            error: role `gpu` declares assets, and no class that fits its needs and holds its companions holds them
              --> roles[3].assets: 2 assets at `/opt/a`, `/opt/b`
              = help: declare none,
                      or change its needs to fit a class that holds them"#]],
    );
}

/// [`leasing`]'s workflow, with a target, `verifier`, of an image of its own, of the agent's job
/// function `check`.
fn calling() -> Value {
    let mut ir = leasing();
    let mut verifier = ir["roles"][3].clone();
    verifier["name"] = json!("verifier");
    verifier["image"] = json!(format!("sha256:{}", "5".repeat(64)));
    verifier["runtime"] = json!({ "target": { "cwd": "/work" } });
    ir["roles"].as_array_mut().unwrap().push(verifier);
    let function = json!({ "name": "check", "job": {
        "target": "verifier", "body": { "file": "//lib/verify.star", "def": "check" },
        "keywords": { "metrics": ["passed"] }, "payload_max_bytes": 1024, "calls": 3,
        "call_timeout_seconds": 60,
    } });
    ir["roles"][0]["runtime"]["agent"]["grants"]
        .as_array_mut()
        .unwrap()
        .push(function);
    ir
}

/// [`calling`]'s workflow, whose target holds the agent's model route and a session, `box`, of a
/// runner of an image of its own.
fn target_holding() -> Value {
    let mut ir = calling();
    let mut boxed = ir["roles"][3].clone();
    boxed["name"] = json!("box");
    boxed["image"] = json!(format!("sha256:{}", "6".repeat(64)));
    ir["roles"].as_array_mut().unwrap().push(boxed);
    let mut session = ir["roles"][0]["runtime"]["agent"]["grants"][1].clone();
    session["name"] = json!("box");
    session["session"]["runner"] = json!("box");
    ir["roles"][4]["runtime"]["target"]["sessions"] = json!([session]);
    ir["roles"][4]["runtime"]["target"]["egress"] =
        ir["roles"][0]["runtime"]["agent"]["egress"].clone();
    ir
}

#[test]
#[expect(clippy::too_many_lines, reason = "most of it is the snapshot")]
fn job_functions() {
    let with = |change: fn(&mut Value)| {
        let mut ir = calling();
        change(&mut ir["roles"][0]["runtime"]["agent"]["grants"][3]);
        ir
    };
    let mut leased = calling();
    leased["roles"][0]["runtime"]["agent"]["grants"][1]["session"]["runner"] = json!("verifier");
    let mut same_image = calling();
    same_image["roles"][4]["image"] = same_image["roles"][3]["image"].clone();
    let mut twice = calling();
    let mut again = twice["roles"][0]["runtime"]["agent"]["grants"][3].clone();
    again["name"] = json!("again");
    twice["roles"][0]["runtime"]["agent"]["grants"]
        .as_array_mut()
        .unwrap()
        .push(again);
    let mut resident = twice.clone();
    resident["roles"][4]["runtime"] = json!({"target": {"lifetime": "work_phase", "cwd": "/"}});
    let mut resident_grants = target_holding();
    resident_grants["roles"][4]["runtime"]["target"]["lifetime"] = json!("work_phase");
    let mut resident_final = resident.clone();
    resident_final["final"]["target"] = json!("verifier");
    let mut uncalled = calling();
    let grants = &mut uncalled["roles"][0]["runtime"]["agent"]["grants"];
    grants.as_array_mut().unwrap().remove(3);
    let mut shared = calling();
    shared["final"]["target"] = json!("verifier");
    check(
        [
            calling(),
            with(|grant| grant["job"]["target"] = json!("final_judge")),
            with(|grant| grant["job"]["target"] = json!("gpu")),
            with(|grant| grant["job"]["payload_max_bytes"] = json!(MAX_OP_PAYLOAD_BYTES + 1)),
            with(|grant| grant["job"]["body"]["file"] = json!("lib/verify.star")),
            leased,
            same_image,
            twice,
            uncalled,
            target_holding(),
            shared,
            resident,
            resident_final,
            resident_grants,
        ],
        &expect![[r#"
            parsed
            error: `final_judge` is the final call's target and `check`'s: give the final call a role no job names
              --> final.target
            error: `verifier` is a target that no job function or final call names: name it from one
              --> roles[4]
            error: `gpu` is a runner: name a target as a job's target
              --> roles[0].runtime.agent.grants[3].job.target
            error: `verifier` is a target that no job function or final call names: name it from one
              --> roles[4]
            error: `check`'s `payload_max_bytes` is 67108865, over the op payload limit of 67108864: give at most that
              --> roles[0].runtime.agent.grants[3].job.payload_max_bytes
            `lib/verify.star` is no label: start it with `//`, the root
            error: `verifier` is a target: name a runner
              --> roles[0].runtime.agent.grants[1].session.runner
            error: `gpu` is a runner that no session names: name it from one
              --> roles[3]
            error: `gpu` runs target `verifier`'s image, sha256:3333333333333333333333333333333333333333333333333333333333333333: give the runner an image no target has
              --> roles[0].runtime.agent.grants[1].session.runner
            error: `verifier` is the target of job functions `check` and `again`: name each target from one function
              --> roles[0].runtime.agent.grants[4].job.target
            error: `verifier` is a target that no job function or final call names: name it from one
              --> roles[4]
            parsed
            error: `verifier` is the final call's target and `check`'s: give the final call a role no job names
              --> final.target
            error: `final_judge` is a target that no job function or final call names: name it from one
              --> roles[2]
            parsed
            error: `verifier` is a shared work sandbox: give the final call a fresh target
              --> final.target
            error: `final_judge` is a target that no job function or final call names: name it from one
              --> roles[2]
            error: model egress requires a `per_call` target
              --> roles[4].runtime.target.egress"#]],
    );
}

/// [`leasing`]'s workflow, with a runner, `checker`, of the image of the final call's target,
/// which the target leases under its grant `box`.
fn target_leasing() -> Value {
    let mut ir = leasing();
    let mut checker = ir["roles"][3].clone();
    checker["name"] = json!("checker");
    checker["image"] = ir["roles"][2]["image"].clone();
    ir["roles"].as_array_mut().unwrap().push(checker);
    ir["roles"][2]["runtime"]["target"]["sessions"] = json!([{ "name": "box", "session": {
        "runner": "checker", "instances": 1, "instance_seconds": 60, "transfer_bytes": 64,
    } }]);
    ir
}

#[test]
fn target_leases() {
    let mut same_image = target_leasing();
    let image = json!(format!("sha256:{}", "4".repeat(64)));
    same_image["roles"][3]["image"] = image.clone();
    same_image["roles"][4]["image"] = image;
    let mut both = target_leasing();
    both["roles"][2]["runtime"]["target"]["sessions"][0]["session"]["runner"] = json!("gpu");
    let mut twice = target_leasing();
    let grants = &mut twice["roles"][2]["runtime"]["target"]["sessions"];
    let mut again = grants[0].clone();
    again["session"]["runner"] = json!([r#"
        parsed
        parsed
        error: `gpu` is named by `agent`'s session `gpu` and `final_judge`'s `box`: name each runner from one session
          --> roles[2].runtime.target.sessions[0].session.runner
        error: `checker` is a runner that no session names: name it from one
          --> roles[4]
        error: `box` also names /roles/2/runtime/target/sessions/0: give each a unique name
          --> roles[2].runtime.target.sessions[1].name
        error: `trainer` is a target: name a runner
          --> roles[2].runtime.target.sessions[0].session.runner"#]);
    grants.as_array_mut().unwrap().insert(0, again);
    check(
        [target_leasing(), same_image, both, twice],
        &expect![[r#"
            parsed
            parsed
            error: `gpu` is named by `agent`'s session `gpu` and `final_judge`'s `box`: name each runner from one session
              --> roles[2].runtime.target.sessions[0].session.runner
            error: `checker` is a runner that no session names: name it from one
              --> roles[4]
            invalid type: sequence, expected a string"#]],
    );
}

#[test]
fn broken_roles() {
    let mut ir = workflow();
    let mut helper = ir["roles"][0].clone();
    helper["name"] = json!("helper");
    ir["roles"].as_array_mut().unwrap().push(helper);
    ir["roles"][2]["runtime"]["target"]["egress"] =
        ir["roles"][0]["runtime"]["agent"]["egress"].clone();
    let grants = &mut ir["roles"][0]["runtime"]["agent"]["grants"];
    let mut submit = now("resubmit");
    submit["now"]["payload_max_bytes"] = json!(MAX_OP_PAYLOAD_BYTES + 1);
    let mut retrain = grants[0].clone();
    retrain["name"] = json!("retrain");
    grants.as_array_mut().unwrap().extend([submit, retrain]);
    ir["final"]["target"] = json!("trainer");
    let mut none = workflow();
    none["roles"].as_array_mut().unwrap().remove(0);
    check(
        [ir, none],
        &expect![[r#"
            error: `resubmit`'s `payload_max_bytes` is 67108865, over the op payload limit of 67108864: give at most that
              --> roles[0].runtime.agent.grants[2].now.payload_max_bytes
            error: `trainer` is the target of job functions `train` and `retrain`: name each target from one function
              --> roles[0].runtime.agent.grants[3].job.target
            error: `trainer` is the final call's target and `train`'s: give the final call a role no job names
              --> final.target
            error: `final_judge` is a target that no job function or final call names: name it from one
              --> roles[2]
            error: no role is an agent: declare an agent
              --> roles"#]],
    );
}

/// The texts that a caller of `submit` gives its arguments, each `(name, text)`, and what
/// reading them against `submit`'s parameters gives.
struct Given(&'static [(&'static str, &'static str)]);

impl Case for Given {
    fn outcome(self) -> String {
        let function = ir::Name::from_static("submit");
        let parameters: BTreeMap<ir::Name, ir::Argument> = serde_json::from_value(json!({
            "finalize": { "type": "bool", "default": false },
            "seed": { "type": "int" },
            "note": { "type": "str", "default": "none" },
        }))
        .unwrap();
        let given = (self.0.iter())
            .map(|(name, text)| (valid::<ir::Name>(name), (*text).to_owned()))
            .collect();
        match ir::argument::read(&function, &parameters, &given) {
            Ok(values) => format!("{values:?}"),
            Err(refused) => refused,
        }
    }
}

#[test]
fn caller_arguments() {
    check(
        [
            Given(&[("seed", "-3")]),
            Given(&[("seed", "+3"), ("finalize", "true"), ("note", "")]),
            Given(&[("seed", "3"), ("finalize", "yes")]),
            Given(&[("seed", "3.5")]),
            Given(&[]),
            Given(&[("seed", "3"), ("mode", "fast")]),
        ],
        &expect![[r#"
            {Name("finalize"): Bool(false), Name("note"): Str("none"), Name("seed"): Int(-3)}
            {Name("finalize"): Bool(true), Name("note"): Str(""), Name("seed"): Int(3)}
            `--arg finalize` is `"yes"`, which is no bool: give it `true` or `false`
            `--arg seed` is `"3.5"`, which `int` can't read: give it decimal digits, after `-` or `+` or neither, from -2^63 to 2^63 - 1
            `--arg seed` is required, as `submit` gives it no default: give it as `--arg seed=<value>`
            `--arg mode` is given, and `submit` takes no such argument: give only those that `ops` lists"#]],
    );
}

/// The lines of an EC2 instance's console that its boot wrote, joined by ` | `.
struct BootLines(&'static str);

impl Case for BootLines {
    fn outcome(self) -> String {
        let lines: Vec<&str> = ec2_boot::boot_lines(self.0).collect();
        format!("{:?}: {}", self.0, lines.join(" | "))
    }
}

/// The user data of a start with a cloud-config, or why it can't be written.
struct UserData(&'static str);

impl Case for UserData {
    fn outcome(self) -> String {
        let start = ec2_boot::Start {
            hard_end_unix_seconds: 2,
            pulls_by_unix_seconds: 1,
            role_image: "roles@sha256:aa".to_owned(),
            sandboxd_image: "sandboxd@sha256:bb".to_owned(),
            confinement: vec![],
            gateway: "172.31.0.10:7433".parse().unwrap(),
            ops: false,
            model: false,
        };
        match ec2_boot::user_data(self.0, &start) {
            Ok(user_data) => {
                let read = ec2_boot::start_in(&user_data).unwrap();
                assert_eq!(read.gateway, start.gateway);
                user_data
            }
            Err(error) => error,
        }
    }
}

#[test]
fn ec2_boot_user_data() {
    check(
        [
            UserData("#cloud-config\n{}\n"),
            UserData("#cloud-config\n# --pumpkin-ec2-part\n"),
        ],
        &expect![[r#"
            Content-Type: multipart/mixed; boundary="pumpkin-ec2-part"
            MIME-Version: 1.0

            --pumpkin-ec2-part
            Content-Type: text/cloud-config

            #cloud-config
            {}

            --pumpkin-ec2-part
            Content-Type: application/x-pumpkin-ec2-start

            pumpkin-ec2 start
            {"hard_end_unix_seconds":2,"pulls_by_unix_seconds":1,"role_image":"roles@sha256:aa","sandboxd_image":"sandboxd@sha256:bb","confinement":[],"gateway":"172.31.0.10:7433","ops":false,"model":false}
            --pumpkin-ec2-part--

            the user data's cloud-config holds `--pumpkin-ec2-part`, the parts' boundary: expected none"#]],
    );
}

#[test]
fn ec2_boot_console() {
    check(
        [
            BootLines("pumpkin-ec2: docker 25.0.18\n[  OK  ] Started docker.service.\n"),
            BootLines("ip-172-31-0-9 login: pumpkin-ec2: the boot's unit ended: success exited 0"),
        ],
        &expect![[r#"
            "pumpkin-ec2: docker 25.0.18\n[  OK  ] Started docker.service.\n": pumpkin-ec2: docker 25.0.18
            "ip-172-31-0-9 login: pumpkin-ec2: the boot's unit ended: success exited 0": pumpkin-ec2: the boot's unit ended: success exited 0"#]],
    );
}
