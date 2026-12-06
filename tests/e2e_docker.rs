#![allow(clippy::expect_used, clippy::unwrap_used, clippy::panic)]

//! Live isolated E2E test suite targeting `compose.test.yml` backends:
//! - Consul (`127.0.0.1:18500`)
//! - Consul KV (`127.0.0.1:18500`)
//! - legacy etcd v2 (`127.0.0.1:12379`)
//! - SkyDNS 2 over etcd v2 (`127.0.0.1:12379`)
//! - ZooKeeper (`127.0.0.1:12181`)
//!
//! Skipped unless `REGISTRATOR_E2E=1` is set so unit/contract suites never touch external services.

use std::collections::BTreeMap;
use std::time::Duration;

use registrator_rust::config::{Config, ZkAclMode};
use registrator_rust::model::{Service, ServicePort};
use registrator_rust::registry::create_adapter;

fn e2e_enabled() -> bool {
    std::env::var("REGISTRATOR_E2E").ok().as_deref() == Some("1")
}

fn e2e_service(id: &str, name: &str, port: u16) -> Service {
    Service {
        id: id.to_owned(),
        name: name.to_owned(),
        port,
        ip: "192.0.2.44".to_owned(),
        tags: vec!["e2e".to_owned()],
        attrs: BTreeMap::from([("env".to_owned(), "isolated-test".to_owned())]),
        ttl: 30,
        origin: ServicePort {
            host_port: port.to_string(),
            host_ip: "192.0.2.44".to_owned(),
            exposed_port: "80".to_owned(),
            exposed_ip: "172.17.0.10".to_owned(),
            port_type: "tcp".to_owned(),
            container_hostname: "e2e-ctr".to_owned(),
            container_id: "e2e0123456789abcdef0123456789abc".to_owned(),
            container_name: "e2e-web".to_owned(),
        },
    }
}

#[tokio::test]
#[ignore = "requires isolated compose.test.yml stack (REGISTRATOR_E2E=1)"]
async fn e2e_consul_and_consul_kv() {
    if !e2e_enabled() {
        return;
    }
    let addr = std::env::var("E2E_CONSUL_ADDR").unwrap_or_else(|_| "127.0.0.1:18500".to_owned());

    // Consul Agent
    let cfg = Config {
        registry_uri: format!("consul://{addr}"),
        cleanup: true,
        ..Default::default()
    };
    let (_, consul) = create_adapter(&cfg, "e2e-host").expect("consul adapter");
    consul.ping().await.expect("consul ping");
    let svc = e2e_service("e2e-host:e2e-web:80", "e2e-web", 18080);
    consul.register(&svc).await.expect("consul register");
    let list = consul.services().await.expect("consul services");
    assert!(list.iter().any(|s| s.id == svc.id));
    consul.deregister(&svc).await.expect("consul deregister");
    let after = consul.services().await.expect("consul services after");
    assert!(!after.iter().any(|s| s.id == svc.id));

    // Consul KV
    let kv_cfg = Config {
        registry_uri: format!("consulkv://{addr}/e2e-reg"),
        ..Default::default()
    };
    let (_, kv) = create_adapter(&kv_cfg, "e2e-host").expect("kv adapter");
    kv.ping().await.expect("kv ping");
    kv.register(&svc).await.expect("kv register");
    kv.deregister(&svc).await.expect("kv deregister");
}

#[tokio::test]
#[ignore = "requires isolated compose.test.yml stack (REGISTRATOR_E2E=1)"]
async fn e2e_etcd_v2_and_skydns2() {
    if !e2e_enabled() {
        return;
    }
    let addr = std::env::var("E2E_ETCD_ADDR").unwrap_or_else(|_| "127.0.0.1:12379".to_owned());

    let etcd_cfg = Config {
        registry_uri: format!("etcd://{addr}/e2e-reg"),
        refresh_ttl: 30,
        refresh_interval: 10,
        ..Default::default()
    };
    let (_, etcd) = create_adapter(&etcd_cfg, "e2e-host").expect("etcd adapter");
    etcd.ping().await.expect("etcd ping");
    let svc = e2e_service("e2e-redis-1", "redis", 16379);
    etcd.register(&svc).await.expect("etcd register");
    etcd.refresh(&svc).await.expect("etcd refresh");
    etcd.deregister(&svc).await.expect("etcd deregister");

    let sky_cfg = Config {
        registry_uri: format!("skydns2://{addr}/cluster.local"),
        refresh_ttl: 30,
        refresh_interval: 10,
        ..Default::default()
    };
    let (_, sky) = create_adapter(&sky_cfg, "e2e-host").expect("skydns2 adapter");
    sky.ping().await.expect("skydns2 ping");
    sky.register(&svc).await.expect("skydns2 register");
    sky.refresh(&svc).await.expect("skydns2 refresh");
    sky.deregister(&svc).await.expect("skydns2 deregister");
}

#[tokio::test]
#[ignore = "requires isolated compose.test.yml stack (REGISTRATOR_E2E=1)"]
async fn e2e_zookeeper_ephemeral_and_cleanup() {
    if !e2e_enabled() {
        return;
    }
    let addr = std::env::var("E2E_ZK_ADDR").unwrap_or_else(|_| "127.0.0.1:12181".to_owned());
    let cfg = Config {
        registry_uri: format!("zookeeper://{addr}/e2e-registrator"),
        zk_acl: ZkAclMode::World,
        ..Default::default()
    };
    let (_, zk) = create_adapter(&cfg, "e2e-host").expect("zk adapter");
    zk.ping().await.expect("zk ping");
    let svc = e2e_service("e2e-host:zk-web:80", "zk-web", 18081);
    zk.register(&svc).await.expect("zk register");
    zk.refresh(&svc).await.expect("zk idempotent refresh");
    tokio::time::sleep(Duration::from_millis(100)).await;
    zk.deregister(&svc).await.expect("zk deregister");
    zk.close().await.expect("zk close");
}
