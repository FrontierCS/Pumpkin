//! The kinds of controller that `pumpkin-admin install` takes, which the host file names too.

use controller_host::host::Kind;

#[test]
fn the_host_file_names_each_kind_as_install_takes_it() {
    for kind in Kind::ALL {
        assert_eq!(serde_json::to_value(kind).unwrap(), kind.name());
    }
}
