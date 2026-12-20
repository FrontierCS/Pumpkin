use aws::EcrHost;

#[test]
fn parses_ecr_hosts_across_partitions_fips_and_dualstack() {
    let cases = [
        (
            "123456789012.dkr.ecr.us-west-1.amazonaws.com",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.DKR.ECR.US-WEST-1.AMAZONAWS.COM",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.us-gov-west-1.amazonaws.com",
            "arn:aws-us-gov:ecr:us-gov-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.cn-north-1.amazonaws.com.cn",
            "arn:aws-cn:ecr:cn-north-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.us-iso-east-1.c2s.ic.gov",
            "arn:aws-iso:ecr:us-iso-east-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr.us-isob-east-1.sc2s.sgov.gov",
            "arn:aws-iso-b:ecr:us-isob-east-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr-fips.us-west-1.amazonaws.com",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr.ecr-fips.us-gov-west-1.amazonaws.com",
            "arn:aws-us-gov:ecr:us-gov-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr-ecr.us-west-1.on.aws",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.DKR-ECR.US-EAST-1.ON.AWS",
            "arn:aws:ecr:us-east-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr-ecr-fips.us-west-1.on.aws",
            "arn:aws:ecr:us-west-1:123456789012:repository/pumpkin/roles",
        ),
        (
            "123456789012.dkr-ecr.us-gov-west-1.on.aws",
            "arn:aws-us-gov:ecr:us-gov-west-1:123456789012:repository/pumpkin/roles",
        ),
    ];
    for (host, expected_arn) in cases {
        let actual = EcrHost::parse(host).map(|parsed| parsed.repository_arn("pumpkin/roles"));
        assert_eq!(actual.as_deref(), Some(expected_arn), "{host}");
    }

    for invalid in [
        "ghcr.io",
        "12345.dkr.ecr.us-west-1.amazonaws.com",
        "12345678901a.dkr.ecr.us-west-1.amazonaws.com",
        "123456789012.dkr.ecr.us-west-1.on.aws",
        "123456789012.dkr-ecr.us-west-1.amazonaws.com",
        "123456789012.dkr.ecr.us-west-1.example.com",
    ] {
        assert!(
            EcrHost::parse(invalid).is_none(),
            "expected `{invalid}` to be rejected"
        );
    }
}
