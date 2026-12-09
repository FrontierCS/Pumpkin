//! STS wire types and `GetCallerIdentity`.

use stdx::Deadline;

use crate::error::{AwsError, Operation};
use crate::query::FormParams;
use crate::services::post_xml_form;
use crate::transport::Transport;

const API_VERSION: &str = "2011-06-15";

/// Caller identity returned by `sts:GetCallerIdentity`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CallerIdentity {
    pub account: String,
    pub arn: String,
}

pub(crate) fn get_caller_identity(
    transport: &Transport,
    deadline: Deadline,
) -> Result<CallerIdentity, AwsError> {
    let op = Operation::StsGetCallerIdentity;
    let params = FormParams::new("GetCallerIdentity", API_VERSION);
    let root = post_xml_form(
        transport,
        op,
        &params,
        "GetCallerIdentityResponse",
        deadline,
    )?;
    let result = root
        .child("GetCallerIdentityResult")
        .ok_or_else(|| AwsError::decode(op, "missing `<GetCallerIdentityResult>`"))?;
    let account = result
        .require_text("Account")
        .map_err(|err| AwsError::decode(op, err))?
        .trim()
        .to_owned();
    let arn = result
        .require_text("Arn")
        .map_err(|err| AwsError::decode(op, err))?
        .trim()
        .to_owned();
    Ok(CallerIdentity { account, arn })
}
