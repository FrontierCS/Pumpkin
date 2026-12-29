use aws::Call;

pub struct Job {
    pub settings: Call,
}

pub const JOB: Job = Job {
    settings: Call::new(["ssm", "get-parameter"]),
};

pub struct Host {
    pub settings: Call,
    pub members: Call,
}

pub const HOST: Host = Host {
    settings: Call::new(["ssm", "get-parameter"]),
    members: Call::new(["ssm", "get-parameter"]),
};
