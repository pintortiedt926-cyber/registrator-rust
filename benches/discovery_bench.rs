#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

use std::collections::BTreeMap;

use criterion::{BenchmarkId, Criterion, criterion_group, criterion_main};
use registrator_rust::discovery::metadata::{extract_service_metadata, parse_escaped_comma};
use registrator_rust::discovery::template::{CompiledTemplate, DisabledHttpFetcher};
use registrator_rust::discovery::{DiscoveryOptions, HostResolver, discover_services};
use registrator_rust::model::{
    ContainerConfig, ContainerHostConfig, ContainerNetworkSettings, ContainerSnapshot,
    ContainerState, PortBinding,
};

#[derive(Debug)]
struct BenchResolver;
impl HostResolver for BenchResolver {
    fn resolve_ip(&self, _host: &str) -> Option<String> {
        Some("192.0.2.10".to_owned())
    }
}

fn synthetic_containers(count: usize) -> Vec<ContainerSnapshot> {
    (0..count)
        .map(|i| {
            let mut exposed = BTreeMap::new();
            let mut ports = BTreeMap::new();
            exposed.insert("80/tcp".to_owned(), serde_json::json!({}));
            exposed.insert("443/tcp".to_owned(), serde_json::json!({}));
            ports.insert(
                "80/tcp".to_owned(),
                Some(vec![PortBinding {
                    host_ip: "0.0.0.0".to_owned(),
                    host_port: (10_000 + (i % 50_000)).to_string(),
                }]),
            );
            ports.insert(
                "443/tcp".to_owned(),
                Some(vec![PortBinding {
                    host_ip: "0.0.0.0".to_owned(),
                    host_port: (20_000 + (i % 40_000)).to_string(),
                }]),
            );
            let mut labels = BTreeMap::new();
            labels.insert("com.example.env".to_owned(), "prod".to_owned());
            labels.insert("SERVICE_80_NAME".to_owned(), format!("web-{i}"));
            labels.insert("SERVICE_443_NAME".to_owned(), format!("web-tls-{i}"));
            ContainerSnapshot {
                id: format!("{i:064x}"),
                name: format!("/svc-{i}"),
                config: ContainerConfig {
                    hostname: format!("ctr-{i}"),
                    image: "registry.example.test/org/app:1.2.3".to_owned(),
                    env: vec![
                        "SERVICE_TAGS=edge,v1,role\\,primary".to_owned(),
                        "SERVICE_REGION=eu-west".to_owned(),
                        "SERVICE_CHECK_HTTP=/health".to_owned(),
                    ],
                    labels,
                    exposed_ports: exposed,
                    ..Default::default()
                },
                state: ContainerState {
                    running: true,
                    ..Default::default()
                },
                host_config: ContainerHostConfig {
                    network_mode: "bridge".to_owned(),
                    ..Default::default()
                },
                network_settings: ContainerNetworkSettings {
                    ip_address: format!("172.17.{}.{}", (i / 250) % 250, (i % 250) + 2),
                    ports,
                    ..Default::default()
                },
                ..Default::default()
            }
        })
        .collect()
}

fn bench_discovery(c: &mut Criterion) {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .expect("runtime");
    let opts = DiscoveryOptions {
        hostname: "bench-host".to_owned(),
        host_ip: "192.0.2.10".to_owned(),
        internal: false,
        explicit: false,
        use_ip_from_label: String::new(),
        refresh_ttl: 30,
    };
    let tmpl = CompiledTemplate::parse(
        "env={{ toUpper (mIndex \"com.example.env\" .Config.Labels) }},cid={{ strSlice .ID 0 12 }}",
    )
    .expect("template");

    let mut group = c.benchmark_group("discover_services_batch");
    for size in [1usize, 10, 100, 1000] {
        let batch = synthetic_containers(size);
        group.bench_with_input(BenchmarkId::new("plain", size), &batch, |b, containers| {
            b.iter(|| {
                rt.block_on(async {
                    let mut total = 0usize;
                    for ctr in containers {
                        let out = discover_services(
                            ctr,
                            None,
                            &opts,
                            None,
                            &BenchResolver,
                            &DisabledHttpFetcher,
                        )
                        .await
                        .expect("ok");
                        total += out.services.len();
                    }
                    total
                })
            });
        });
        group.bench_with_input(
            BenchmarkId::new("with_go_template", size),
            &batch,
            |b, containers| {
                b.iter(|| {
                    rt.block_on(async {
                        let mut total = 0usize;
                        for ctr in containers {
                            let out = discover_services(
                                ctr,
                                None,
                                &opts,
                                Some(&tmpl),
                                &BenchResolver,
                                &DisabledHttpFetcher,
                            )
                            .await
                            .expect("ok");
                            total += out.services.len();
                        }
                        total
                    })
                });
            },
        );
    }
    group.finish();

    c.bench_function("parse_escaped_comma_16_tags", |b| {
        let input = r"alpha,beta\,one,gamma,delta,epsilon\,two,zeta,eta,theta,iota,kappa,lambda,mu,nu,xi,omicron,pi";
        b.iter(|| parse_escaped_comma(input));
    });

    let sample = &synthetic_containers(1)[0].config;
    c.bench_function("extract_service_metadata", |b| {
        b.iter(|| extract_service_metadata(sample, "80"));
    });
}

criterion_group!(benches, bench_discovery);
criterion_main!(benches);
