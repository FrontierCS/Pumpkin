//! IAM AWS Query operations (`GetInstanceProfile` and paginated `SimulatePrincipalPolicy`).

use std::collections::BTreeSet;

use stdx::Deadline;

use crate::error::{AwsError, Operation};
use crate::query::FormParams;
use crate::services::{MAX_PAGES, post_xml_form};
use crate::transport::Transport;
use crate::xml::Element;
use crate::{InstanceProfile, ProfileRole};

const API_VERSION: &str = "2010-05-08";

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum ContextKeyType {
    String,
    Boolean,
}

impl ContextKeyType {
    const fn as_str(self) -> &'static str {
        match self {
            Self::String => "string",
            Self::Boolean => "boolean",
        }
    }
}

pub(crate) struct ContextEntry<'a> {
    pub(crate) key: &'a str,
    pub(crate) kind: ContextKeyType,
    pub(crate) values: &'a [String],
}

pub(crate) struct EvaluationResult {
    pub(crate) eval_action_name: String,
    pub(crate) eval_resource_name: Option<String>,
    pub(crate) eval_decision: String,
    pub(crate) missing_context_values: Vec<String>,
    pub(crate) resource_specific_results: Vec<ResourceSpecificResult>,
}

pub(crate) struct ResourceSpecificResult {
    pub(crate) eval_resource_name: String,
    pub(crate) eval_resource_decision: String,
    pub(crate) missing_context_values: Vec<String>,
}

pub(crate) fn get_instance_profile(
    transport: &Transport,
    name: &str,
    deadline: Deadline,
) -> Result<InstanceProfile, AwsError> {
    let op = Operation::IamGetInstanceProfile;
    let mut params = FormParams::new("GetInstanceProfile", API_VERSION);
    params.push("InstanceProfileName", name);
    let root = post_xml_form(
        transport,
        op,
        &params,
        "GetInstanceProfileResponse",
        deadline,
    )?;
    let profile = root
        .child("GetInstanceProfileResult")
        .and_then(|res| res.child("InstanceProfile"))
        .ok_or_else(|| {
            AwsError::decode(op, "missing `<GetInstanceProfileResult><InstanceProfile>`")
        })?;
    let arn = profile
        .require_text("Arn")
        .map_err(|err| AwsError::decode(op, err))?
        .trim()
        .to_owned();
    let mut roles = Vec::new();
    if let Some(roles_el) = profile.child("Roles") {
        for member in roles_el.children("member") {
            let role_arn = member
                .require_text("Arn")
                .map_err(|err| AwsError::decode(op, err))?
                .trim()
                .to_owned();
            roles.push(ProfileRole { arn: role_arn });
        }
    }
    Ok(InstanceProfile { arn, roles })
}

pub(crate) fn simulate_principal_policy(
    transport: &Transport,
    principal: &str,
    actions: &[&str],
    resources: &[&str],
    context: &[ContextEntry<'_>],
    deadline: Deadline,
) -> Result<Vec<EvaluationResult>, AwsError> {
    let op = Operation::IamSimulatePrincipalPolicy;
    if actions.is_empty() {
        return Err(AwsError::invalid_request(
            op,
            "SimulatePrincipalPolicy requires at least one action",
        ));
    }
    let mut results = Vec::new();
    let mut marker: Option<String> = None;
    let mut seen_markers = BTreeSet::new();
    let mut pages = 0_usize;

    loop {
        pages += 1;
        if pages > MAX_PAGES {
            return Err(AwsError::decode(
                op,
                format!("SimulatePrincipalPolicy exceeded limit of {MAX_PAGES} pages"),
            ));
        }
        let params =
            build_simulate_params(principal, actions, resources, context, marker.as_deref());
        let root = post_xml_form(
            transport,
            op,
            &params,
            "SimulatePrincipalPolicyResponse",
            deadline,
        )?;
        let result = root
            .child("SimulatePrincipalPolicyResult")
            .ok_or_else(|| AwsError::decode(op, "missing `<SimulatePrincipalPolicyResult>`"))?;
        collect_evaluations(result, op, &mut results)?;
        let Some(next) = next_marker(result, op)? else {
            break;
        };
        if !seen_markers.insert(next.clone()) {
            return Err(AwsError::decode(
                op,
                "SimulatePrincipalPolicy pagination repeated `<Marker>`",
            ));
        }
        marker = Some(next);
    }
    Ok(results)
}

fn build_simulate_params(
    principal: &str,
    actions: &[&str],
    resources: &[&str],
    context: &[ContextEntry<'_>],
    marker: Option<&str>,
) -> FormParams {
    let mut params = FormParams::new("SimulatePrincipalPolicy", API_VERSION);
    params.push("PolicySourceArn", principal);
    params.push_query_list("ActionNames", actions);
    if !resources.is_empty() {
        params.push_query_list("ResourceArns", resources);
    }
    for (idx, entry) in context.iter().enumerate() {
        let i = idx + 1;
        params.push(
            format!("ContextEntries.member.{i}.ContextKeyName"),
            entry.key,
        );
        params.push(
            format!("ContextEntries.member.{i}.ContextKeyType"),
            entry.kind.as_str(),
        );
        for (v_idx, value) in entry.values.iter().enumerate() {
            params.push(
                format!(
                    "ContextEntries.member.{i}.ContextKeyValues.member.{}",
                    v_idx + 1
                ),
                value.as_str(),
            );
        }
    }
    params.push_opt("Marker", marker);
    params
}

fn collect_evaluations(
    result: &Element,
    op: Operation,
    out: &mut Vec<EvaluationResult>,
) -> Result<(), AwsError> {
    let list = result
        .child("EvaluationResults")
        .ok_or_else(|| AwsError::decode(op, "missing `<EvaluationResults>`"))?;
    for member in list.children("member") {
        let eval_action_name = member
            .require_text("EvalActionName")
            .map_err(|err| AwsError::decode(op, err))?
            .trim()
            .to_owned();
        let eval_resource_name = member
            .text_of("EvalResourceName")
            .map(|s| s.trim().to_owned());
        let eval_decision = member
            .require_text("EvalDecision")
            .map_err(|err| AwsError::decode(op, err))?
            .trim()
            .to_owned();
        let missing_context_values = collect_members(member, "MissingContextValues");
        let mut resource_specific_results = Vec::new();
        if let Some(specific) = member.child("ResourceSpecificResults") {
            for item in specific.children("member") {
                resource_specific_results.push(ResourceSpecificResult {
                    eval_resource_name: item
                        .require_text("EvalResourceName")
                        .map_err(|err| AwsError::decode(op, err))?
                        .trim()
                        .to_owned(),
                    eval_resource_decision: item
                        .require_text("EvalResourceDecision")
                        .map_err(|err| AwsError::decode(op, err))?
                        .trim()
                        .to_owned(),
                    missing_context_values: collect_members(item, "MissingContextValues"),
                });
            }
        }
        out.push(EvaluationResult {
            eval_action_name,
            eval_resource_name,
            eval_decision,
            missing_context_values,
            resource_specific_results,
        });
    }
    Ok(())
}

fn collect_members(parent: &Element, child_name: &str) -> Vec<String> {
    let Some(list) = parent.child(child_name) else {
        return Vec::new();
    };
    list.children("member")
        .map(|m| m.text.trim().to_owned())
        .filter(|s| !s.is_empty())
        .collect()
}

fn next_marker(result: &Element, op: Operation) -> Result<Option<String>, AwsError> {
    match result.text_of("IsTruncated").map(str::trim) {
        None | Some("" | "false") => Ok(None),
        Some("true") => result
            .non_empty_text_of("Marker")
            .map(|s| Some(s.to_owned()))
            .ok_or_else(|| {
                AwsError::decode(
                    op,
                    "truncated SimulatePrincipalPolicy response is missing `<Marker>`",
                )
            }),
        Some(other) => Err(AwsError::decode(
            op,
            format!("unexpected `<IsTruncated>` value `{other}`"),
        )),
    }
}
