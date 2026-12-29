use aws::Call;

/// The provider's `aws` CLI calls.
pub struct Calls {
    pub identity: Call,
    pub launch: Call,
    pub set_timer: Call,
    pub unset_timer: Call,
    pub describe: Call,
    pub terminate: Call,
    pub console: Call,
}

pub const CALLS: Calls = Calls {
    identity: Call::new(["sts", "get-caller-identity"]),
    launch: Call::new(["ec2", "run-instances"]),
    set_timer: Call::new(["scheduler", "create-schedule"]),
    unset_timer: Call::new(["scheduler", "delete-schedule"]),
    describe: Call::new(["ec2", "describe-instances"]),
    terminate: Call::new(["ec2", "terminate-instances"]),
    console: Call::new(["ec2", "get-console-output"]),
};
