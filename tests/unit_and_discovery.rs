#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use registrator_rust::config::{
    CliAction, Config, DeregisterMode, LogFormat, ZkAclMode, parse_cli, redact_uri,
};
use registrator_rust::discovery::metadata::{
    combine_tags, extract_service_metadata, parse_escaped_comma,
};
use registrator_rust::discovery::template::{
    CompiledTemplate, DisabledHttpFetcher, TemplateHttpFetcher, Value,
};
use registrator_rust::discovery::{DiscoveryOptions, HostResolver, discover_services};
use registrator_rust::error::{RegistratorError, Result};
use registrator_rust::model::{ContainerConfig, ContainerSnapshot};
use registrator_rust::registry::create_adapter;

#[derive(Debug)]
struct StaticResolver(BTreeMap<String, String>);

impl HostResolver for StaticResolver {
    fn resolve_ip(&self, host: &str) -> Option<String> {
        self.0.get(host).cloned()
    }
}

#[derive(Debug)]
struct MockHttpFetcher(BTreeMap<String, Vec<u8>>);

#[async_trait]
impl TemplateHttpFetcher for MockHttpFetcher {
    async fn get(&self, url: &str) -> Result<Vec<u8>> {
        self.0
            .get(url)
            .cloned()
            .ok_or_else(|| RegistratorError::Http(format!("404 mock: {url}")))
    }
}

fn svec(items: &[&str]) -> Vec<String> {
    items.iter().map(|s| (*s).to_owned()).collect()
}

fn load_fixture(name: &str) -> ContainerSnapshot {
    let path = format!("{}/tests/fixtures/{name}", env!("CARGO_MANIFEST_DIR"));
    let bytes = std::fs::read(&path).expect("fixture must exist");
    ContainerSnapshot::from_inspect_json(&bytes).expect("fixture JSON must parse")
}

// ============================================================================
// Ported upstream tests: bridge/bridge_test.go & bridge/util_test.go
// ============================================================================

#[test]
fn upstream_bridge_new_error_on_empty_uri() {
    let cfg = Config {
        registry_uri: String::new(),
        ..Default::default()
    };
    assert!(create_adapter(&cfg, "host1").is_err());
}

#[test]
fn upstream_bridge_new_valid_schemes() {
    for uri in [
        "consul://127.0.0.1:8500",
        "consul://",
        "consul:",
        "consul-tls://127.0.0.1:8501",
        "consulkv://127.0.0.1:8500/services",
        "etcd://127.0.0.1:2379/services",
        "etcd://",
        "skydns2://127.0.0.1:4001/cluster.local",
        "skydns2:///cluster.local",
    ] {
        let cfg = Config {
            registry_uri: uri.to_owned(),
            ..Default::default()
        };
        assert!(create_adapter(&cfg, "host1").is_ok(), "uri failed: {uri}");
    }
}

#[test]
fn upstream_test_escaped_comma_and_exact_reverse_order() {
    let cases: &[(&str, &[&str])] = &[
        ("", &[]),
        ("foobar", &["foobar"]),
        ("foo,bar", &["bar", "foo"]),
        (r"foo\,bar", &["foo,bar"]),
        (r"foo,bar\,baz", &["bar,baz", "foo"]),
        (r"\,foobar\,", &[",foobar,"]),
        (",,,,foo,,,bar,,,", &["bar", "foo"]),
        (",,,,", &[]),
        (r",,\,,", &[","]),
        ("one,two,three", &["three", "two", "one"]),
        (r"/(;\,:-_)/", &["/(;,:-_)/"]),
    ];
    for (input, expected) in cases {
        let got = parse_escaped_comma(input);
        assert_eq!(got, svec(expected), "input={input:?}");
    }
    assert_eq!(
        combine_tags(&["master,backups", "env=prod,zone=a", "udp"]),
        svec(&["backups", "master", "zone=a", "env=prod", "udp"])
    );
}

// ============================================================================
// CLI compatibility & validation tests
// ============================================================================

#[test]
fn cli_version_help_and_bool_never_swallows_uri() {
    let env = BTreeMap::new();

    assert_eq!(
        parse_cli(&svec(&["registrator", "--version"]), &env).expect("version"),
        CliAction::PrintVersion
    );

    for help_flag in ["-h", "-help", "--help"] {
        match parse_cli(&svec(&["registrator", help_flag]), &env).expect("help") {
            CliAction::PrintHelp { exit_code, .. } => assert_eq!(exit_code, 0),
            other => panic!("unexpected action for {help_flag}: {other:?}"),
        }
    }

    // Critical Go flag behavior: boolean flags MUST NOT consume the registry URI!
    let action = parse_cli(
        &svec(&[
            "registrator",
            "-cleanup",
            "-internal=true",
            "-explicit=1",
            "--deregister=on-success",
            "-ip",
            "192.0.2.5",
            "-useIpFromLabel",
            "com.example.ip",
            "-resync",
            "30",
            "-retry-attempts",
            "-1",
            "-retry-interval=500",
            "-tags",
            "global,prod",
            "-ttl",
            "60",
            "-ttl-refresh",
            "20",
            "consul://127.0.0.1:8500",
        ]),
        &env,
    )
    .expect("valid cli");

    let CliAction::Run(cfg) = action else {
        panic!("expected Run");
    };
    assert!(cfg.cleanup);
    assert!(cfg.internal);
    assert!(cfg.explicit);
    assert_eq!(cfg.deregister, DeregisterMode::OnSuccess);
    assert_eq!(cfg.host_ip, "192.0.2.5");
    assert_eq!(cfg.use_ip_from_label, "com.example.ip");
    assert_eq!(cfg.resync_interval, 30);
    assert_eq!(cfg.retry_attempts, -1);
    assert_eq!(cfg.retry_interval_ms, 500);
    assert_eq!(cfg.force_tags, "global,prod");
    assert_eq!(cfg.refresh_ttl, 60);
    assert_eq!(cfg.refresh_interval, 20);
    assert_eq!(cfg.registry_uri, "consul://127.0.0.1:8500");
    assert!(!cfg.allow_script_checks);
    assert!(!cfg.template_http.enabled);
    assert_eq!(cfg.zk_acl, ZkAclMode::Safe);
    assert_eq!(cfg.log_format, LogFormat::Legacy);
}

#[test]
fn cli_rejects_missing_extra_unknown_and_invalid_values() {
    let env = BTreeMap::new();

    // Missing URI -> CliUsage (exit 2)
    assert!(matches!(
        parse_cli(&svec(&["registrator"]), &env),
        Err(RegistratorError::CliUsage(_))
    ));
    // Options after URI -> CliUsage (exit 2)
    assert!(matches!(
        parse_cli(
            &svec(&["registrator", "consul://localhost:8500", "-cleanup"]),
            &env
        ),
        Err(RegistratorError::CliUsage(_))
    ));
    // Unknown flag -> CliUsage (exit 2)
    assert!(matches!(
        parse_cli(
            &svec(&["registrator", "-does-not-exist", "consul://localhost:8500"]),
            &env
        ),
        Err(RegistratorError::CliUsage(_))
    ));
    // Bad bool -> CliUsage
    assert!(matches!(
        parse_cli(
            &svec(&["registrator", "-cleanup=maybe", "consul://localhost:8500"]),
            &env
        ),
        Err(RegistratorError::CliUsage(_))
    ));
    // TTL without ttl-refresh -> Config (exit 1)
    assert!(matches!(
        parse_cli(
            &svec(&["registrator", "-ttl", "30", "consul://localhost:8500"]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    // ttl-refresh without ttl -> Config (exit 1)
    assert!(matches!(
        parse_cli(
            &svec(&[
                "registrator",
                "-ttl-refresh",
                "10",
                "consul://localhost:8500"
            ]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    // ttl <= ttl-refresh -> Config
    assert!(matches!(
        parse_cli(
            &svec(&[
                "registrator",
                "-ttl",
                "10",
                "-ttl-refresh",
                "10",
                "consul://localhost:8500"
            ]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    // Negative ttl/refresh/resync/retry-attempts -> Config (upstream bugfix)
    assert!(matches!(
        parse_cli(
            &svec(&["registrator", "-ttl", "-5", "consul://localhost:8500"]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    assert!(matches!(
        parse_cli(
            &svec(&["registrator", "-resync", "-1", "consul://localhost:8500"]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    assert!(matches!(
        parse_cli(
            &svec(&[
                "registrator",
                "-retry-attempts",
                "-2",
                "consul://localhost:8500"
            ]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    // retry-interval <= 0 or overflow -> Config
    assert!(matches!(
        parse_cli(
            &svec(&[
                "registrator",
                "-retry-interval",
                "0",
                "consul://localhost:8500"
            ]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    assert!(matches!(
        parse_cli(
            &svec(&[
                "registrator",
                "-retry-interval",
                "999999999",
                "consul://localhost:8500"
            ]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    // Invalid deregister -> Config
    assert!(matches!(
        parse_cli(
            &svec(&[
                "registrator",
                "-deregister",
                "never",
                "consul://localhost:8500"
            ]),
            &env
        ),
        Err(RegistratorError::Config(_))
    ));
    // Control chars in URI -> SecurityPolicy
    assert!(matches!(
        parse_cli(&svec(&["registrator", "consul://127.0.0.1:8500\r\n"]), &env),
        Err(RegistratorError::SecurityPolicy(_))
    ));
}

#[test]
fn secret_redaction_covers_uri_and_debug() {
    let redacted = redact_uri("consul://alice:supersecret@127.0.0.1:8500/path?token=tok123&dc=dc1");
    assert!(!redacted.contains("supersecret"));
    assert!(!redacted.contains("tok123"));
    assert!(redacted.contains("dc=dc1"));

    let mut env = BTreeMap::new();
    env.insert("CONSUL_HTTP_TOKEN".to_owned(), "my-secret-token".to_owned());
    env.insert(
        "CONSUL_HTTP_AUTH".to_owned(),
        "admin:my-secret-pass".to_owned(),
    );
    env.insert("ZK_AUTH".to_owned(), "digest:zkuser:zkpass".to_owned());
    let CliAction::Run(cfg) =
        parse_cli(&svec(&["registrator", "consul://127.0.0.1:8500"]), &env).expect("ok")
    else {
        panic!("expected Run");
    };
    let dbg = format!("{cfg:?}");
    assert!(!dbg.contains("my-secret-token"));
    assert!(!dbg.contains("my-secret-pass"));
    assert!(!dbg.contains("zkpass"));
}

// ============================================================================
// Pure discovery mapping tests across all synthetic fixtures
// ============================================================================

#[tokio::test]
async fn discovery_single_port_bridge_and_label_ip_cidr() {
    let snap = load_fixture("single_port_bridge.json");
    let resolver = StaticResolver(BTreeMap::from([(
        "test-host".to_owned(),
        "192.0.2.50".to_owned(),
    )]));
    let opts = DiscoveryOptions {
        hostname: "test-host".to_owned(),
        host_ip: String::new(),
        internal: false,
        explicit: false,
        use_ip_from_label: String::new(),
        refresh_ttl: 30,
    };
    let out = discover_services(&snap, None, &opts, None, &resolver, &DisabledHttpFetcher)
        .await
        .expect("discover");
    assert_eq!(out.services.len(), 1);
    let svc = &out.services[0];
    assert_eq!(svc.id, "test-host:redis.0:6379");
    assert_eq!(svc.name, "db");
    assert_eq!(svc.ip, "192.0.2.50");
    assert_eq!(svc.port, 10000);
    assert_eq!(svc.ttl, 30);
    // Exact upstream reversed order + escaped comma unescaping
    assert_eq!(svc.tags, svec(&["role,primary", "backups", "master"]));
    assert_eq!(svc.attrs.get("region").map(String::as_str), Some("us2"));
    assert!(!svc.attrs.contains_key("name"));
    assert!(!svc.attrs.contains_key("tags"));
    assert!(!svc.attrs.contains_key("id"));

    // With -useIpFromLabel stripping CIDR suffix
    let mut label_opts = opts.clone();
    label_opts.use_ip_from_label = "com.example.ip".to_owned();
    let out2 = discover_services(
        &snap,
        None,
        &label_opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("discover");
    assert_eq!(out2.services[0].ip, "198.51.100.42");

    // container:<id> linked IP overrides -useIpFromLabel (upstream bridge.go:326-339 precedence)
    let out3 = discover_services(
        &snap,
        Some("203.0.113.7"),
        &label_opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("discover");
    assert_eq!(out3.services[0].ip, "203.0.113.7");

    // With -internal uses exposed IP and port
    let mut internal_opts = opts;
    internal_opts.internal = true;
    let out4 = discover_services(
        &snap,
        None,
        &internal_opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("discover");
    assert_eq!(out4.services[0].ip, "172.17.0.2");
    assert_eq!(out4.services[0].port, 6379);
}

#[tokio::test]
async fn discovery_multi_port_overrides_ignore_and_unpublished() {
    let snap = load_fixture("multi_port_overrides.json");
    let resolver = StaticResolver(BTreeMap::new());
    let opts = DiscoveryOptions {
        hostname: "h1".to_owned(),
        host_ip: String::new(),
        internal: false,
        explicit: false,
        use_ip_from_label: String::new(),
        refresh_ttl: 0,
    };
    let out = discover_services(&snap, None, &opts, None, &resolver, &DisabledHttpFetcher)
        .await
        .expect("discover");

    // Port 9090 unpublished (null binding) -> skipped
    // Port 8080 has SERVICE_8080_IGNORE=false (non-empty!) -> ignored (matches Go bridge.go:278)
    assert_eq!(out.services.len(), 2);

    let https = out.services.iter().find(|s| s.port == 4443).expect("443");
    assert_eq!(https.id, "https.12345");
    assert_eq!(https.name, "https"); // port-specific name -> NO -443 suffix!
    assert_eq!(https.attrs.get("sni").map(String::as_str), Some("enabled"));
    assert_eq!(
        https.attrs.get("tier").map(String::as_str),
        Some("frontend")
    );
    assert_eq!(https.tags, svec(&["edge", "www"]));

    let http = out.services.iter().find(|s| s.port == 8000).expect("80");
    assert_eq!(http.id, "h1:nginx.0:80");
    // Port-specific label overrides port-specific env!
    assert_eq!(http.name, "http");
}

#[tokio::test]
async fn discovery_udp_and_tcp_same_port_and_explicit() {
    let snap = load_fixture("udp_and_tcp_same_port.json");
    let resolver = StaticResolver(BTreeMap::new());
    let opts = DiscoveryOptions {
        hostname: "h1".to_owned(),
        host_ip: String::new(),
        internal: false,
        explicit: false,
        use_ip_from_label: String::new(),
        refresh_ttl: 0,
    };
    let out = discover_services(&snap, None, &opts, None, &resolver, &DisabledHttpFetcher)
        .await
        .expect("discover");
    assert_eq!(out.services.len(), 2);

    let tcp = out
        .services
        .iter()
        .find(|s| s.origin.port_type == "tcp")
        .expect("tcp");
    assert_eq!(tcp.id, "h1:dns-node:53");
    assert_eq!(tcp.name, "coredns-53"); // is_group = true, no port-specific name
    assert_eq!(tcp.tags, svec(&["internal", "dns"]));

    let udp = out
        .services
        .iter()
        .find(|s| s.origin.port_type == "udp")
        .expect("udp");
    assert_eq!(udp.id, "h1:dns-node:53:udp");
    assert_eq!(udp.name, "coredns-53");
    assert_eq!(udp.tags, svec(&["internal", "dns", "udp"]));

    // -explicit skips services without SERVICE_NAME
    let mut explicit_opts = opts;
    explicit_opts.explicit = true;
    let out_exp = discover_services(
        &snap,
        None,
        &explicit_opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("discover");
    assert!(out_exp.services.is_empty());
}

#[tokio::test]
async fn discovery_host_overlay_ipv6_short_id_and_empty_ignore() {
    let resolver = StaticResolver(BTreeMap::from([(
        "node-a".to_owned(),
        "192.0.2.1".to_owned(),
    )]));
    let opts = DiscoveryOptions {
        hostname: "node-a".to_owned(),
        host_ip: String::new(),
        internal: false,
        explicit: false,
        use_ip_from_label: String::new(),
        refresh_ttl: 0,
    };

    // --net=host uses ExposedPorts fallback
    let host_snap = load_fixture("host_network.json");
    let host_out = discover_services(
        &host_snap,
        None,
        &opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("host");
    assert_eq!(host_out.services.len(), 1);
    assert_eq!(host_out.services[0].name, "node-exporter");
    assert_eq!(host_out.services[0].port, 9100);
    assert_eq!(host_out.services[0].ip, "192.0.2.1");

    // Overlay network picks Networks[NetworkMode].IPAddress
    let overlay_snap = load_fixture("overlay_network.json");
    let overlay_out = discover_services(
        &overlay_snap,
        None,
        &opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("overlay");
    assert_eq!(overlay_out.services[0].ip, "10.30.0.12");
    assert_eq!(overlay_out.services[0].port, 31000);

    // -ip overrides overlay IP
    let mut forced = opts.clone();
    forced.host_ip = "203.0.113.55".to_owned();
    let forced_out = discover_services(
        &overlay_snap,
        None,
        &forced,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("forced");
    assert_eq!(forced_out.services[0].ip, "203.0.113.55");

    // IPv6 + multiple bindings picks published[0], short ID does not panic, empty SERVICE_IGNORE kept in Attrs
    let v6_snap = load_fixture("ipv6_and_multi_binding.json");
    let v6_out = discover_services(&v6_snap, None, &opts, None, &resolver, &DisabledHttpFetcher)
        .await
        .expect("v6");
    assert_eq!(v6_out.services.len(), 1);
    assert_eq!(v6_out.services[0].ip, "2001:db8::10");
    assert_eq!(v6_out.services[0].port, 48443);
    assert_eq!(
        v6_out.services[0].attrs.get("ignore").map(String::as_str),
        Some("")
    );

    // Missing/empty fields never panic; traversal in SERVICE_ID is rejected
    let bad_snap = ContainerSnapshot::from_inspect_json(
        br#"{
            "Id": "abc",
            "Name": "no-slash",
            "Config": {
                "Image": "app:1",
                "Env": ["SERVICE_ID=../../escape"]
            },
            "HostConfig": { "NetworkMode": "host" }
        }"#,
    )
    .expect("parse");
    let bad_out = discover_services(
        &bad_snap,
        None,
        &opts,
        None,
        &resolver,
        &DisabledHttpFetcher,
    )
    .await
    .expect("no panic");
    assert!(bad_out.services.is_empty());
}

// ============================================================================
// Go text/template engine & all 13 custom functions
// ============================================================================

#[tokio::test]
async fn go_template_all_custom_functions_and_pipelines() {
    let snap = load_fixture("single_port_bridge.json");
    let mut responses = BTreeMap::new();
    responses.insert(
        "https://meta.example.test/info".to_owned(),
        br#"{"Additional":{"Country":"US"},"Items":["first","second"],"Num":42}"#.to_vec(),
    );
    let fetcher = Arc::new(MockHttpFetcher(responses));

    let cases: &[(&str, &str)] = &[
        ("plain,tags", "plain,tags"),
        ("id={{ strSlice .ID 0 12 }}", "id=111111111111"),
        ("tail={{ strSlice \"abcdef\" 3 }}", "tail=def"),
        ("rev={{ strSlice \"abcdef\" 4 2 }}", "rev=ef"),
        ("oob={{ strSlice \"abc\" 0 99 }}", "oob=abc"),
        (
            "env0={{ sIndex 0 .Config.Env }}",
            "env0=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin",
        ),
        (
            "envlast={{ sIndex -1 .Config.Env }}",
            "envlast=SERVICE_REGION=us2",
        ),
        (
            "envclamp={{ sIndex 999 .Config.Env }}",
            "envclamp=SERVICE_REGION=us2",
        ),
        (
            "envnegclamp={{ sIndex -999 .Config.Env }}",
            "envnegclamp=PATH=/usr/local/sbin:/usr/local/bin:/usr/sbin:/usr/bin",
        ),
        (
            "lbl={{ mIndex \"com.example.env\" .Config.Labels }}",
            "lbl=staging",
        ),
        (
            "lblmiss={{ mIndex \"missing\" .Config.Labels }}",
            "lblmiss=",
        ),
        ("up={{ toUpper \"FoO\" }}", "up=FOO"),
        ("lo={{ toLower \"FoO\" }}", "lo=foo"),
        ("rep={{ replace -1 \"=\" \"\" \"=foo=\" }}", "rep=foo"),
        ("rep1={{ replace 1 \"a\" \"X\" \"banana\" }}", "rep1=bXnana"),
        ("sp={{ split \"/\" \"a/b/c\" | join \"-\" }}", "sp=a-b-c"),
        (
            "si={{ splitIndex -1 \"/\" \"arn:aws:ecs:r:1:task/uuid-123\" }}",
            "si=uuid-123",
        ),
        (
            "m1={{ matchFirstElement \"^SERVICE_\" .Config.Env }}",
            "m1=SERVICE_NAME=db",
        ),
        (
            "ma={{ matchAllElements \"^SERVICE_(NAME|REGION)=\" .Config.Env | join \";\" }}",
            "ma=SERVICE_NAME=db;SERVICE_REGION=us2",
        ),
        (
            "json={{ $b := httpGet \"https://meta.example.test/info\" }}{{ jsonParse $b \"Additional::Country\" }},{{ jsonParse $b \"Items::[1]\" }},{{ jsonParse $b \"Num\" }}",
            "json=US,second,42",
        ),
        ("trim= {{- /* comment */ -}} {{ \"ok\" -}}", "trim=ok"),
        (
            "ctrl={{ if eq .State.Running true }}up{{ else }}down{{ end }}",
            "ctrl=up",
        ),
        (
            "with={{ with .Config.Hostname }}{{ toUpper . }}{{ end }}",
            "with=REDIS-HOST-01",
        ),
        (
            "range={{ range $i, $a := .Args }}{{ $i }}:{{ $a }}{{ end }}",
            "range=0:redis-server",
        ),
        ("printf={{ printf \"%s:%04d\" \"n\" 7 }}", "printf=n:0007"),
        (
            "builtins={{ len .Args }},{{ index .Args 0 }},{{ slice \"hello\" 1 4 }}",
            "builtins=1,redis-server,ell",
        ),
        (
            "esc={{ html \"<b>\" }}|{{ urlquery \"a b\" }}",
            "esc=&lt;b&gt;|a+b",
        ),
    ];

    for (src, expected) in cases {
        let tmpl = CompiledTemplate::parse(src).unwrap_or_else(|e| panic!("parse {src:?}: {e}"));
        let got = tmpl
            .execute_container(&snap, fetcher.as_ref())
            .await
            .unwrap_or_else(|e| panic!("exec {src:?}: {e}"));
        assert_eq!(got, *expected, "template={src:?}");
    }

    // Unicode mid-codepoint strSlice does NOT panic (returns lossy UTF-8 instead of crashing).
    let uni = CompiledTemplate::parse("{{ strSlice \"привет\" 0 3 }}").expect("parse");
    let _ = uni
        .execute_container(&snap, fetcher.as_ref())
        .await
        .expect("no panic");

    // DisabledHttpFetcher blocks httpGet with explicit SecurityPolicy error.
    let http_tmpl = CompiledTemplate::parse("{{ httpGet \"http://example.com\" }}").expect("parse");
    let err = http_tmpl
        .execute_container(&snap, &DisabledHttpFetcher)
        .await
        .expect_err("must block httpGet by default");
    assert!(matches!(err, RegistratorError::SecurityPolicy(_)));

    // Invalid regex returns TemplateEval error without panicking (Go calls regexp.MustCompile).
    let bad_re = CompiledTemplate::parse("{{ matchFirstElement \"[unclosed\" .Config.Env }}")
        .expect("parse");
    assert!(
        bad_re
            .execute_container(&snap, &DisabledHttpFetcher)
            .await
            .is_err()
    );

    // sIndex on empty slice returns TemplateEval error without panicking.
    let empty_idx = CompiledTemplate::parse("{{ sIndex 0 .Config.Cmd }}").expect("parse");
    assert!(
        empty_idx
            .execute_container(&snap, &DisabledHttpFetcher)
            .await
            .is_err()
    );

    // Step limit stops huge range loops cleanly.
    let big_val = Value::Slice((0..60_000).map(Value::Int).collect());
    let loop_tmpl = CompiledTemplate::parse("{{ range . }}x{{ end }}").expect("parse");
    assert!(
        loop_tmpl
            .execute_value(&big_val, &DisabledHttpFetcher, Duration::from_secs(2))
            .await
            .is_err()
    );
}

#[tokio::test]
async fn container_metadata_is_never_executed_as_template() {
    let snap = ContainerSnapshot::from_inspect_json(
        br#"{
            "Id": "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa",
            "Name": "/untrusted",
            "Config": {
                "Image": "app:1",
                "Env": ["SERVICE_TAGS={{ httpGet \"http://169.254.169.254\" }}"]
            },
            "HostConfig": { "NetworkMode": "host" },
            "NetworkSettings": {
                "Ports": {
                    "80/tcp": [{ "HostIp": "192.0.2.9", "HostPort": "80" }]
                }
            }
        }"#,
    )
    .expect("parse");
    let opts = DiscoveryOptions {
        hostname: "h1".to_owned(),
        host_ip: String::new(),
        internal: false,
        explicit: false,
        use_ip_from_label: String::new(),
        refresh_ttl: 0,
    };
    let out = discover_services(
        &snap,
        None,
        &opts,
        None,
        &StaticResolver(BTreeMap::new()),
        &DisabledHttpFetcher,
    )
    .await
    .expect("must treat SERVICE_TAGS literally");
    assert_eq!(
        out.services[0].tags,
        vec!["{{ httpGet \"http://169.254.169.254\" }}"]
    );
}

#[test]
fn metadata_edge_cases_empty_and_conflicts() {
    let mut cfg = ContainerConfig {
        env: vec![
            "SERVICE_80_TAGS=p1".to_owned(),
            "SERVICE_TAGS=global".to_owned(),
            "SERVICE_-1_NAME=neg".to_owned(),
            "SERVICE_EMPTY=".to_owned(),
        ],
        ..Default::default()
    };
    cfg.labels
        .insert("SERVICE_TAGS".to_owned(), "lbl-global".to_owned());
    let m = extract_service_metadata(&cfg, "80");
    assert_eq!(m.values.get("tags").map(String::as_str), Some("p1"));
    assert_eq!(m.values.get("empty").map(String::as_str), Some(""));
    assert!(!m.values.contains_key("name"));
}
