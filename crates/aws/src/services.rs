//! Service wire encoders and response decoders for the 12 AWS API operations Pumpkin calls.

pub mod ec2;
pub(crate) mod iam;
pub mod scheduler;
pub(crate) mod ssm;
pub mod sts;

use stdx::Deadline;

use crate::error::{AwsError, Operation};
use crate::query::FormParams;
use crate::transport::{HttpRequest, Method, Transport};
use crate::xml::{self, Element};

pub(crate) const MAX_PAGES: usize = 100;

const FORM_CONTENT_TYPE: &str = "application/x-www-form-urlencoded; charset=utf-8";

pub(crate) fn post_xml_form(
    transport: &Transport,
    operation: Operation,
    params: &FormParams,
    expected_root: &str,
    deadline: Deadline,
) -> Result<Element, AwsError> {
    let body = params.encode();
    let headers = [("Content-Type".to_owned(), FORM_CONTENT_TYPE.to_owned())];
    let response = transport.send(
        &HttpRequest {
            operation,
            method: Method::Post,
            path: "/",
            query: &[],
            headers: &headers,
            body: &body,
        },
        deadline,
    )?;
    parse_xml_root(operation, &response.body, expected_root)
}

fn parse_xml_root(
    operation: Operation,
    body: &[u8],
    expected_root: &str,
) -> Result<Element, AwsError> {
    let text = std::str::from_utf8(body)
        .map_err(|_| AwsError::decode(operation, "response body is not valid UTF-8"))?;
    let root = xml::parse(text).map_err(|err| AwsError::decode(operation, err))?;
    if root.name != expected_root {
        return Err(AwsError::decode(
            operation,
            format!(
                "expected `<{expected_root}>` root element, got `<{}>`",
                root.name
            ),
        ));
    }
    Ok(root)
}

pub(crate) fn next_xml_token(
    root: &Element,
    operation: Operation,
) -> Result<Option<String>, AwsError> {
    let Some(child) = root.child("nextToken") else {
        return Ok(None);
    };
    if child.text.is_empty() {
        return Ok(None);
    }
    if child.text.trim().is_empty() {
        return Err(AwsError::decode(
            operation,
            "response contained a whitespace-only `<nextToken>`",
        ));
    }
    Ok(Some(child.text.clone()))
}
