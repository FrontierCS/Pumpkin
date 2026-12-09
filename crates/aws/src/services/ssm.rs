//! SSM AWS JSON 1.1 `GetParameter` operation.

use serde_json::{Value, json};
use stdx::Deadline;

use crate::error::{AwsError, Operation};
use crate::transport::{HttpRequest, Method, Transport};

pub(crate) fn get_parameter(
    transport: &Transport,
    name: &str,
    deadline: Deadline,
) -> Result<String, AwsError> {
    let op = Operation::SsmGetParameter;
    let body = serde_json::to_vec(&json!({ "Name": name })).map_err(|err| {
        AwsError::invalid_request(op, format!("failed to encode request JSON: {err}"))
    })?;
    let headers = [
        (
            "Content-Type".to_owned(),
            "application/x-amz-json-1.1".to_owned(),
        ),
        (
            "X-Amz-Target".to_owned(),
            "AmazonSSM.GetParameter".to_owned(),
        ),
    ];
    let response = transport.send(
        &HttpRequest {
            operation: op,
            method: Method::Post,
            path: "/",
            query: &[],
            headers: &headers,
            body: &body,
        },
        deadline,
    )?;
    let parsed: Value = serde_json::from_slice(&response.body)
        .map_err(|err| AwsError::decode(op, format!("response is not valid JSON: {err}")))?;
    parsed
        .get("Parameter")
        .and_then(|param| param.get("Value"))
        .and_then(Value::as_str)
        .map(str::to_owned)
        .ok_or_else(|| {
            AwsError::decode(op, "GetParameter response missing string `Parameter.Value`")
        })
}
