//! `EventBridge` Scheduler REST-JSON wire types and operations (`CreateSchedule`,
//! `DeleteSchedule`).

use serde_json::{Value, json};
use stdx::Deadline;

use crate::error::{AwsError, Operation};
use crate::query::encode_component;
use crate::transport::{HttpRequest, Method, Transport};

/// Request fields for creating an `EventBridge` Scheduler one-shot schedule.
#[derive(Clone, Copy, Debug)]
pub struct CreateSchedule<'a> {
    pub group: &'a str,
    pub name: &'a str,
    pub schedule_expression: &'a str,
    pub timezone: &'a str,
    pub target_arn: &'a str,
    pub target_role_arn: &'a str,
    pub target_input: &'a str,
    pub client_token: &'a str,
}

/// Outcome of `scheduler:DeleteSchedule`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DeleteOutcome {
    Deleted,
    NotFound,
}

pub(crate) fn create_schedule(
    transport: &Transport,
    req: &CreateSchedule<'_>,
    deadline: Deadline,
) -> Result<(), AwsError> {
    let op = Operation::SchedulerCreateSchedule;
    validate_scheduler_name("group", req.group, op)?;
    validate_scheduler_name("name", req.name, op)?;
    validate_client_token(req.client_token, op)?;
    let path = format!("/schedules/{}", encode_component(req.name));
    let payload = json!({
        "ActionAfterCompletion": "DELETE",
        "ClientToken": req.client_token,
        "FlexibleTimeWindow": { "Mode": "OFF" },
        "GroupName": req.group,
        "ScheduleExpression": req.schedule_expression,
        "ScheduleExpressionTimezone": req.timezone,
        "Target": {
            "Arn": req.target_arn,
            "Input": req.target_input,
            "RoleArn": req.target_role_arn,
        },
    });
    let body = serde_json::to_vec(&payload).map_err(|err| {
        AwsError::invalid_request(op, format!("failed to encode request JSON: {err}"))
    })?;
    let headers = [("Content-Type".to_owned(), "application/json".to_owned())];
    let response = transport.send(
        &HttpRequest {
            operation: op,
            method: Method::Post,
            path: &path,
            query: &[],
            headers: &headers,
            body: &body,
        },
        deadline,
    )?;
    let parsed: Value = serde_json::from_slice(&response.body)
        .map_err(|err| AwsError::decode(op, format!("response is not valid JSON: {err}")))?;
    let arn = parsed
        .get("ScheduleArn")
        .and_then(Value::as_str)
        .filter(|s| !s.trim().is_empty());
    if arn.is_none() {
        return Err(AwsError::decode(
            op,
            "CreateSchedule response missing non-empty `ScheduleArn`",
        ));
    }
    Ok(())
}

pub(crate) fn delete_schedule(
    transport: &Transport,
    group: &str,
    name: &str,
    deadline: Deadline,
) -> Result<DeleteOutcome, AwsError> {
    let op = Operation::SchedulerDeleteSchedule;
    validate_scheduler_name("group", group, op)?;
    validate_scheduler_name("name", name, op)?;
    let path = format!("/schedules/{}", encode_component(name));
    let client_token = transport.random_hex_token(op)?;
    let query = [
        ("clientToken".to_owned(), client_token),
        ("groupName".to_owned(), group.to_owned()),
    ];
    match transport.send(
        &HttpRequest {
            operation: op,
            method: Method::Delete,
            path: &path,
            query: &query,
            headers: &[],
            body: &[],
        },
        deadline,
    ) {
        Ok(response) => {
            if !response.body.iter().all(u8::is_ascii_whitespace) {
                let parsed: Value = serde_json::from_slice(&response.body).map_err(|err| {
                    AwsError::decode(
                        op,
                        format!("DeleteSchedule response is not valid JSON: {err}"),
                    )
                })?;
                if !parsed.is_object() {
                    return Err(AwsError::decode(
                        op,
                        "DeleteSchedule response body must be empty or a JSON object",
                    ));
                }
            }
            Ok(DeleteOutcome::Deleted)
        }
        Err(error) if error.is_code("ResourceNotFoundException") => Ok(DeleteOutcome::NotFound),
        Err(error) => Err(error),
    }
}

/// Validates `EventBridge` Scheduler's `Name` constraint (`[0-9a-zA-Z-_.]{1,64}`),
/// rejecting `.` and `..`.
fn validate_scheduler_name(label: &str, value: &str, op: Operation) -> Result<(), AwsError> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.');
    if !(1..=64).contains(&value.len())
        || matches!(value, "." | "..")
        || !value.bytes().all(allowed)
    {
        return Err(AwsError::invalid_request(
            op,
            format!(
                "invalid EventBridge Scheduler {label} `{}`: must be 1 to 64 ASCII \
                 `[0-9a-zA-Z-_.]` characters and not `.` or `..`",
                value.escape_debug()
            ),
        ));
    }
    Ok(())
}

fn validate_client_token(token: &str, op: Operation) -> Result<(), AwsError> {
    let allowed = |b: u8| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_');
    if !(1..=64).contains(&token.len()) || !token.bytes().all(allowed) {
        return Err(AwsError::invalid_request(
            op,
            "Scheduler ClientToken must be 1 to 64 ASCII `[a-zA-Z0-9-_]` characters",
        ));
    }
    Ok(())
}
