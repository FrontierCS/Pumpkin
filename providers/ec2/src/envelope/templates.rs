//! What the read of an envelope takes of its launch templates, as
//! `ec2:DescribeLaunchTemplateVersions` returns them: instance types and profile names ([`named`]).

use std::collections::BTreeSet;

use aws::ec2::LaunchTemplateData;

/// What a set of templates names, each value once.
#[derive(Debug, Default)]
pub(crate) struct Named {
    pub(crate) instance_types: BTreeSet<String>,
    /// The names of the instance profiles.
    pub(crate) profiles: BTreeSet<String>,
}

pub(crate) fn named<'d>(templates: impl IntoIterator<Item = &'d LaunchTemplateData>) -> Named {
    let mut named = Named::default();
    for data in templates {
        named.instance_types.extend(data.instance_type.clone());
        let name = match (
            &data.iam_instance_profile_name,
            &data.iam_instance_profile_arn,
        ) {
            (Some(name), _) => Some(name.as_str()),
            // Of an ARN, the name follows the path.
            (None, Some(arn)) => Some(arn.rsplit_once('/').map_or(arn.as_str(), |(_, name)| name)),
            (None, None) => None,
        };
        named.profiles.extend(name.map(str::to_owned));
    }
    named
}
