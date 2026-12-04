//! The S3 endpoint is a setting a project's admin can change, so a private address is refused
//! unless `storage.s3_allow_hosts` lists it, and metadata-service addresses always are.

use slonbase::s3::{self, Client, Config};

fn config(endpoint: &str) -> Config {
    Config {
        endpoint: endpoint.into(),
        bucket: "files".into(),
        region: "us-east-1".into(),
        access_key: "key".into(),
        secret: "secret".into(),
        force_path_style: true,
    }
}

#[test]
fn private_endpoints_need_the_allow_list() {
    for endpoint in [
        "http://127.0.0.1:9000",
        "http://10.0.0.5:9000",
        "http://192.168.1.10",
        "http://[::1]:9000",
        "http://[fd00::1]:9000",
    ] {
        let err = Client::new(config(endpoint))
            .err()
            .expect(endpoint)
            .to_string();
        assert!(err.contains("storage.s3_allow_hosts"), "{endpoint}: {err}");
    }
    // a public address is fine, and a name is checked when it is resolved
    assert!(Client::new(config("https://93.184.216.34")).is_ok());
    assert!(Client::new(config("https://s3.example.com")).is_ok());

    // listed hosts are allowed (and only those)
    s3::allow_private_hosts(&["10.0.0.5".into(), "[::1]".into()]);
    assert!(Client::new(config("http://10.0.0.5:9000")).is_ok());
    assert!(Client::new(config("http://[::1]:9000")).is_ok());
    assert!(Client::new(config("http://10.0.0.6:9000")).is_err());

    // metadata-service addresses never are
    s3::allow_private_hosts(&["169.254.169.254".into()]);
    let err = Client::new(config("http://169.254.169.254"))
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("metadata"), "{err}");
}
