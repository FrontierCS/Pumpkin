use std::ops::RangeInclusive;

/// The ports that a job's gateway listens on, on port 0. They are Linux's default range of
/// ephemeral ports. The install requires the host's range to be within them.
// https://github.com/torvalds/linux/blob/adc218676eef25575469234709c2d87185ca223a/net/ipv4/af_inet.c#L1805
// https://github.com/torvalds/linux/blob/adc218676eef25575469234709c2d87185ca223a/Documentation/networking/ip-sysctl.rst#L1341-L1348
pub const GATEWAY_PORTS: RangeInclusive<u16> = 32768..=60999;

#[cfg(test)]
mod tests {
    use expect_test::expect_file;
    use serde_json::json;

    use super::GATEWAY_PORTS;

    #[test]
    fn deploy_aws_admits_the_gateway_ports() {
        let ports = json!({ "from": GATEWAY_PORTS.start(), "to": GATEWAY_PORTS.end() });
        expect_file!["../../../../deploy/aws/gateway_ports.json"]
            .assert_eq(&format!("{ports:#}\n"));
    }
}
