use boxcraft_remote::ServerUrl;
use proptest::collection::vec;
use proptest::option;
use proptest::prelude::{Strategy, any, prop_assert_eq, prop_oneof, proptest};
use std::net::{Ipv4Addr, Ipv6Addr};

fn host() -> impl Strategy<Value = String> {
    prop_oneof![
        vec("[a-zA-Z]([a-zA-Z0-9-]{0,10}[a-zA-Z0-9])?", 1..4).prop_map(|labels| labels.join(".")),
        any::<Ipv4Addr>().prop_map(|ip| ip.to_string()),
        any::<Ipv6Addr>().prop_map(|ip| format!("[{ip}]")),
    ]
}

/// A server URL as a person may type it: either scheme, any port or none, a base path, a trailing
/// slash and the RPC endpoint or not.
///
/// Every path segment is non-empty. A doubled slash such as `http://a//api/v1/rpc` is the bug in the
/// follow-up issue: its base URL keeps a trailing slash and parses to a different value.
fn typed() -> impl Strategy<Value = String> {
    (any::<bool>(), host(), option::of(1_u16..), vec("[a-zA-Z0-9_~-]{1,8}", 0..4), any::<bool>(), any::<bool>())
        // A base path that itself ends in the RPC path, followed by the RPC path, is ambiguous: the
        // parser removes one RPC suffix only. That predates this test, so leave the shape out here.
        .prop_filter("a base path ending in the RPC path, then the RPC path", |(_, _, _, segments, rpc, _)| {
            !(*rpc && segments.ends_with(&["api".to_owned(), "v1".to_owned(), "rpc".to_owned()]))
        })
        .prop_map(|(tls, host, port, segments, rpc, slash)| {
            let scheme = if tls { "https" } else { "http" };
            let port = port.map(|port| format!(":{port}")).unwrap_or_default();
            let path: String = segments.iter().map(|segment| format!("/{segment}")).collect();
            let rpc = if rpc { "/api/v1/rpc" } else { "" };
            let slash = if slash { "/" } else { "" };
            format!("{scheme}://{host}{port}{path}{rpc}{slash}")
        })
}

proptest! {
    #![proptest_config(craft_testkit::prop::config(256))]

    #[test]
    fn a_server_url_parses_back_from_its_base_and_rpc_urls(input in typed()) {
        let url = ServerUrl::parse(&input).unwrap();
        prop_assert_eq!(ServerUrl::parse(&url.base_url()), Ok(url.clone()));
        prop_assert_eq!(ServerUrl::parse(&url.rpc_url()), Ok(url));
    }
}
