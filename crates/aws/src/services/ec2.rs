//! EC2 wire types and operations (`RunInstances`, `DescribeInstances`, `TerminateInstances`,
//! `StartInstances`, `GetConsoleOutput`, `DescribeLaunchTemplateVersions`).

use std::collections::BTreeSet;
use std::fmt;
use std::net::Ipv4Addr;
use std::str::FromStr as _;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use stdx::Deadline;

use crate::error::{AwsError, Operation};
use crate::query::FormParams;
use crate::services::{MAX_PAGES, next_xml_token, post_xml_form};
use crate::transport::Transport;
use crate::xml::Element;

const API_VERSION: &str = "2016-11-15";

/// Resource tag specification applied on `ec2:RunInstances`.
#[derive(Clone, Copy, Debug)]
pub struct TagSpecification<'a> {
    pub resource_type: &'a str,
    pub tags: &'a [(&'a str, &'a str)],
}

/// Request fields for launching one EC2 instance from a launch template.
#[derive(Clone, Copy, Debug)]
pub struct RunInstances<'a> {
    pub launch_template_id: &'a str,
    pub launch_template_version: u64,
    pub user_data: &'a str,
    pub client_token: &'a str,
    pub tag_specifications: &'a [TagSpecification<'a>],
}

/// Filter entry for `ec2:DescribeInstances`; `values` must be non-empty.
#[derive(Clone, Copy, Debug)]
pub struct Filter<'a> {
    pub name: &'a str,
    pub values: &'a [&'a str],
}

/// EC2 instance lifecycle state.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstanceState {
    Pending,
    Running,
    ShuttingDown,
    Terminated,
    Stopping,
    Stopped,
}

impl InstanceState {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Running => "running",
            Self::ShuttingDown => "shutting-down",
            Self::Terminated => "terminated",
            Self::Stopping => "stopping",
            Self::Stopped => "stopped",
        }
    }

    /// True unless the instance is `shutting-down` or `terminated`.
    pub const fn is_live(self) -> bool {
        !matches!(self, Self::ShuttingDown | Self::Terminated)
    }

    fn parse(raw: &str) -> Result<Self, String> {
        match raw.trim() {
            "pending" => Ok(Self::Pending),
            "running" => Ok(Self::Running),
            "shutting-down" => Ok(Self::ShuttingDown),
            "terminated" => Ok(Self::Terminated),
            "stopping" => Ok(Self::Stopping),
            "stopped" => Ok(Self::Stopped),
            other => Err(format!("unknown EC2 instance state `{other}`")),
        }
    }
}

impl fmt::Display for InstanceState {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Key/value tag attached to an EC2 instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Tag {
    pub key: String,
    pub value: String,
}

/// Unified description of an EC2 instance from `ec2:DescribeInstances`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Instance {
    pub instance_id: String,
    pub state: InstanceState,
    pub launch_time: Option<String>,
    pub private_ip_address: Option<Ipv4Addr>,
    pub public_ip_address: Option<Ipv4Addr>,
    pub iam_instance_profile_arn: Option<String>,
    pub tags: Vec<Tag>,
}

/// Launch template fields read from `ec2:DescribeLaunchTemplateVersions`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LaunchTemplateData {
    pub instance_type: Option<String>,
    pub iam_instance_profile_arn: Option<String>,
    pub iam_instance_profile_name: Option<String>,
}

pub(crate) fn run_instances(
    transport: &Transport,
    req: &RunInstances<'_>,
    deadline: Deadline,
) -> Result<String, AwsError> {
    let op = Operation::Ec2RunInstances;
    validate_ec2_client_token(req.client_token, op)?;
    let mut params = FormParams::new("RunInstances", API_VERSION);
    params.push("MinCount", "1");
    params.push("MaxCount", "1");
    params.push("LaunchTemplate.LaunchTemplateId", req.launch_template_id);
    params.push(
        "LaunchTemplate.Version",
        req.launch_template_version.to_string(),
    );
    params.push("InstanceInitiatedShutdownBehavior", "terminate");
    params.push("MetadataOptions.HttpEndpoint", "enabled");
    params.push("MetadataOptions.HttpTokens", "required");
    params.push("MetadataOptions.HttpPutResponseHopLimit", "1");
    params.push("UserData", STANDARD.encode(req.user_data.as_bytes()));
    params.push("ClientToken", req.client_token);
    for (spec_idx, spec) in req.tag_specifications.iter().enumerate() {
        let s = spec_idx + 1;
        params.push(
            format!("TagSpecification.{s}.ResourceType"),
            spec.resource_type,
        );
        for (tag_idx, (key, value)) in spec.tags.iter().enumerate() {
            let t = tag_idx + 1;
            params.push(format!("TagSpecification.{s}.Tag.{t}.Key"), *key);
            params.push(format!("TagSpecification.{s}.Tag.{t}.Value"), *value);
        }
    }
    let root = post_xml_form(transport, op, &params, "RunInstancesResponse", deadline)?;
    let instances_set = root
        .child("instancesSet")
        .ok_or_else(|| AwsError::decode(op, "missing `<instancesSet>` in RunInstancesResponse"))?;
    let items: Vec<&Element> = instances_set.children("item").collect();
    let [item] = items.as_slice() else {
        return Err(AwsError::decode(
            op,
            format!(
                "expected exactly 1 `<item>` in `<instancesSet>`, got {}",
                items.len()
            ),
        ));
    };
    item.require_text("instanceId")
        .map(|id| id.trim().to_owned())
        .map_err(|err| AwsError::decode(op, err))
}

pub(crate) fn describe_instances(
    transport: &Transport,
    filters: &[Filter<'_>],
    deadline: Deadline,
) -> Result<Vec<Instance>, AwsError> {
    let op = Operation::Ec2DescribeInstances;
    for filter in filters {
        if filter.name.is_empty() || filter.values.is_empty() {
            return Err(AwsError::invalid_request(
                op,
                "DescribeInstances filter name and values must be non-empty",
            ));
        }
    }
    paginate_ec2(
        transport,
        op,
        "DescribeInstancesResponse",
        deadline,
        |next_token| {
            let mut params = FormParams::new("DescribeInstances", API_VERSION);
            // Omit `MaxResults`, which EC2 evaluates before `Filters` and amplifies page counts.
            for (i, filter) in filters.iter().enumerate() {
                let idx = i + 1;
                params.push(format!("Filter.{idx}.Name"), filter.name);
                for (j, value) in filter.values.iter().enumerate() {
                    params.push(format!("Filter.{idx}.Value.{}", j + 1), *value);
                }
            }
            params.push_opt("NextToken", next_token);
            params
        },
        collect_described_instances,
    )
}

pub(crate) fn terminate_instances(
    transport: &Transport,
    ids: &[&str],
    deadline: Deadline,
) -> Result<(), AwsError> {
    if ids.is_empty() {
        return Ok(());
    }
    let op = Operation::Ec2TerminateInstances;
    let mut params = FormParams::new("TerminateInstances", API_VERSION);
    params.push_ec2_list("InstanceId", ids);
    let root = post_xml_form(
        transport,
        op,
        &params,
        "TerminateInstancesResponse",
        deadline,
    )?;
    if root.child("instancesSet").is_none() {
        return Err(AwsError::decode(
            op,
            "missing `<instancesSet>` in TerminateInstancesResponse",
        ));
    }
    Ok(())
}

pub(crate) fn start_instances(
    transport: &Transport,
    ids: &[&str],
    deadline: Deadline,
) -> Result<(), AwsError> {
    if ids.is_empty() {
        return Ok(());
    }
    let op = Operation::Ec2StartInstances;
    let mut params = FormParams::new("StartInstances", API_VERSION);
    params.push_ec2_list("InstanceId", ids);
    let root = post_xml_form(transport, op, &params, "StartInstancesResponse", deadline)?;
    if root.child("instancesSet").is_none() {
        return Err(AwsError::decode(
            op,
            "missing `<instancesSet>` in StartInstancesResponse",
        ));
    }
    Ok(())
}

pub(crate) fn get_console_output(
    transport: &Transport,
    instance_id: &str,
    deadline: Deadline,
) -> Result<String, AwsError> {
    let op = Operation::Ec2GetConsoleOutput;
    let mut params = FormParams::new("GetConsoleOutput", API_VERSION);
    params.push("InstanceId", instance_id);
    params.push("Latest", "true");
    let root = post_xml_form(transport, op, &params, "GetConsoleOutputResponse", deadline)?;
    let Some(raw) = root.text_of("output").filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    let compact: Vec<u8> = raw.bytes().filter(|b| !b.is_ascii_whitespace()).collect();
    let decoded = STANDARD
        .decode(&compact)
        .map_err(|err| AwsError::decode(op, format!("invalid base64 in `<output>`: {err}")))?;
    Ok(String::from_utf8_lossy(&decoded).into_owned())
}

pub(crate) fn describe_launch_template_versions(
    transport: &Transport,
    template_id: &str,
    version: u64,
    deadline: Deadline,
) -> Result<Vec<LaunchTemplateData>, AwsError> {
    let op = Operation::Ec2DescribeLaunchTemplateVersions;
    let version_str = version.to_string();
    paginate_ec2(
        transport,
        op,
        "DescribeLaunchTemplateVersionsResponse",
        deadline,
        |next_token| {
            let mut params = FormParams::new("DescribeLaunchTemplateVersions", API_VERSION);
            params.push("LaunchTemplateId", template_id);
            params.push("LaunchTemplateVersion.1", version_str.as_str());
            params.push_opt("NextToken", next_token);
            params
        },
        collect_template_versions,
    )
}

fn paginate_ec2<T>(
    transport: &Transport,
    op: Operation,
    expected_root: &str,
    deadline: Deadline,
    build_params: impl Fn(Option<&str>) -> FormParams,
    collect_page: impl Fn(&Element, Operation, &mut Vec<T>) -> Result<(), AwsError>,
) -> Result<Vec<T>, AwsError> {
    let mut out = Vec::new();
    let mut next_token: Option<String> = None;
    let mut seen_tokens = BTreeSet::new();
    let mut pages = 0_usize;

    loop {
        pages += 1;
        if pages > MAX_PAGES {
            return Err(AwsError::decode(
                op,
                format!("{op} exceeded limit of {MAX_PAGES} pages"),
            ));
        }
        let params = build_params(next_token.as_deref());
        let root = post_xml_form(transport, op, &params, expected_root, deadline)?;
        collect_page(&root, op, &mut out)?;
        let Some(token) = next_xml_token(&root, op)? else {
            break;
        };
        if !seen_tokens.insert(token.clone()) {
            return Err(AwsError::decode(
                op,
                format!("{op} pagination repeated `<nextToken>`"),
            ));
        }
        next_token = Some(token);
    }
    Ok(out)
}

fn validate_ec2_client_token(token: &str, op: Operation) -> Result<(), AwsError> {
    if !(1..=64).contains(&token.len()) || !token.bytes().all(|b| b.is_ascii_graphic()) {
        return Err(AwsError::invalid_request(
            op,
            "EC2 ClientToken must be 1 to 64 printable ASCII characters",
        ));
    }
    Ok(())
}

fn collect_described_instances(
    root: &Element,
    op: Operation,
    out: &mut Vec<Instance>,
) -> Result<(), AwsError> {
    let Some(reservations) = root.child("reservationSet") else {
        return Ok(());
    };
    for reservation in reservations.children("item") {
        let Some(set) = reservation.child("instancesSet") else {
            continue;
        };
        for item in set.children("item") {
            out.push(parse_instance(item, op)?);
        }
    }
    Ok(())
}

fn parse_instance(item: &Element, op: Operation) -> Result<Instance, AwsError> {
    let instance_id = item
        .require_text("instanceId")
        .map_err(|err| AwsError::decode(op, err))?
        .trim()
        .to_owned();
    let state_name = item
        .child("instanceState")
        .ok_or_else(|| AwsError::decode(op, "missing `<instanceState>`"))?
        .require_text("name")
        .map_err(|err| AwsError::decode(op, err))?;
    let state = InstanceState::parse(state_name).map_err(|err| AwsError::decode(op, err))?;
    let launch_time = item
        .non_empty_text_of("launchTime")
        .map(|s| s.trim().to_owned());
    let private_ip_address = parse_optional_ipv4(item, "privateIpAddress", op)?;
    // EC2 Query names the public IPv4 field `<ipAddress>`, not `<publicIpAddress>`.
    let public_ip_address = parse_optional_ipv4(item, "ipAddress", op)?;
    let iam_instance_profile_arn = item
        .child("iamInstanceProfile")
        .and_then(|profile| profile.non_empty_text_of("arn"))
        .map(|s| s.trim().to_owned());
    let mut tags = Vec::new();
    if let Some(tag_set) = item.child("tagSet") {
        for tag in tag_set.children("item") {
            let key = tag
                .require_text("key")
                .map_err(|err| AwsError::decode(op, err))?
                .to_owned();
            let value = tag.text_of("value").unwrap_or("").to_owned();
            tags.push(Tag { key, value });
        }
    }
    Ok(Instance {
        instance_id,
        state,
        launch_time,
        private_ip_address,
        public_ip_address,
        iam_instance_profile_arn,
        tags,
    })
}

fn parse_optional_ipv4(
    item: &Element,
    field: &str,
    op: Operation,
) -> Result<Option<Ipv4Addr>, AwsError> {
    let Some(raw) = item.non_empty_text_of(field).map(str::trim) else {
        return Ok(None);
    };
    Ipv4Addr::from_str(raw).map(Some).map_err(|err| {
        AwsError::decode(
            op,
            format!(
                "invalid IPv4 address `{}` in `<{field}>`: {err}",
                raw.escape_debug()
            ),
        )
    })
}

fn collect_template_versions(
    root: &Element,
    op: Operation,
    out: &mut Vec<LaunchTemplateData>,
) -> Result<(), AwsError> {
    let Some(set) = root.child("launchTemplateVersionSet") else {
        return Ok(());
    };
    for item in set.children("item") {
        let data = item
            .child("launchTemplateData")
            .ok_or_else(|| AwsError::decode(op, "missing `<launchTemplateData>`"))?;
        let profile = data.child("iamInstanceProfile");
        out.push(LaunchTemplateData {
            instance_type: data
                .non_empty_text_of("instanceType")
                .map(|s| s.trim().to_owned()),
            iam_instance_profile_arn: profile
                .and_then(|p| p.non_empty_text_of("arn"))
                .map(|s| s.trim().to_owned()),
            iam_instance_profile_name: profile
                .and_then(|p| p.non_empty_text_of("name"))
                .map(|s| s.trim().to_owned()),
        });
    }
    Ok(())
}
