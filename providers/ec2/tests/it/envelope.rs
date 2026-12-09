//! What the read of an envelope takes of its launch templates, as EC2 describes them: the
//! instance types and the instance profiles that the policies' placeholders are filled from
//! (`templates`, which this binary compiles itself, as the crate keeps it private).

use aws::ec2::LaunchTemplateData;
use expect_test::expect;

#[path = "../../src/envelope/templates.rs"]
mod templates;

use templates::named;

use super::check;

/// A template, as deploy/aws makes one, of `instance_type`.
fn template(instance_type: &str) -> LaunchTemplateData {
    LaunchTemplateData {
        instance_type: Some(instance_type.to_owned()),
        iam_instance_profile_arn: Some(
            "arn:aws:iam::123456789012:instance-profile/pumpkin-sandbox".to_owned(),
        ),
        iam_instance_profile_name: None,
    }
}

#[test]
fn templates() {
    let by_name = LaunchTemplateData {
        instance_type: Some("c6a.4xlarge".to_owned()),
        iam_instance_profile_arn: None,
        iam_instance_profile_name: Some("pumpkin-sandbox".to_owned()),
    };
    let other = LaunchTemplateData {
        instance_type: Some("c6a.4xlarge".to_owned()),
        iam_instance_profile_arn: None,
        iam_instance_profile_name: Some("pumpkin-other".to_owned()),
    };
    let bare = LaunchTemplateData {
        instance_type: None,
        iam_instance_profile_arn: None,
        iam_instance_profile_name: None,
    };
    let cases = [
        ("as deploy/aws makes them", template("c6a.4xlarge")),
        ("a profile by its name", by_name),
        ("another profile", other),
        ("no instance type or profile", bare),
    ];
    let lines = cases.map(|(case, large)| {
        let data = [template("c6a.2xlarge"), large];
        format!("{case}: {:?}", named(&data))
    });
    check(
        lines,
        &expect![[r#"
        as deploy/aws makes them: Named { instance_types: {"c6a.2xlarge", "c6a.4xlarge"}, profiles: {"pumpkin-sandbox"} }
        a profile by its name: Named { instance_types: {"c6a.2xlarge", "c6a.4xlarge"}, profiles: {"pumpkin-sandbox"} }
        another profile: Named { instance_types: {"c6a.2xlarge", "c6a.4xlarge"}, profiles: {"pumpkin-other", "pumpkin-sandbox"} }
        no instance type or profile: Named { instance_types: {"c6a.2xlarge"}, profiles: {"pumpkin-sandbox"} }"#]],
    );
}
