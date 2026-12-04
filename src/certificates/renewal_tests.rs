use super::*;

const BLOG: &str = "blog.example.invalid";
const ALIAS: &str = "alias.other.invalid";
const P384: &str = "1.3.132.0.34";
const P256: &str = "1.2.840.10045.3.1.7";

fn curve(der: &[u8]) -> String {
    let (_, certificate) = parse_x509_certificate(der).unwrap();
    certificate
        .public_key()
        .algorithm
        .parameters
        .as_ref()
        .unwrap()
        .as_oid()
        .unwrap()
        .to_id_string()
}

fn state(fixture: &Fixture) -> PathBuf {
    fixture.dir.join("state/certificates")
}

fn orders(fixture: &Fixture) -> usize {
    fixture.service.state.lock().unwrap().orders.len()
}

fn install_p256(fixture: &Fixture) -> Vec<u8> {
    let mut blog = Vec::new();
    for hostname in [BLOG, ALIAS] {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(vec![hostname.into()]).unwrap();
        params.not_before = time::OffsetDateTime::now_utc() - time::Duration::seconds(60);
        params.not_after = time::OffsetDateTime::now_utc() + time::Duration::hours(3);
        let certificate = params
            .signed_by(&key, &fixture.service.ca, &fixture.service.key)
            .unwrap();
        atomic_json(
            &bundle_path(&state(fixture), hostname),
            &CertificateBundle {
                hostname: hostname.into(),
                chain_pem: format!("{}{}", certificate.pem(), fixture.service.ca.pem()),
                key_pem: key.serialize_pem(),
            },
        )
        .unwrap();
        if hostname == BLOG {
            blog = certificate.der().to_vec();
        }
    }
    let managed = fixture
        .manager
        .inner
        .resolver
        .managed
        .read()
        .unwrap()
        .clone();
    fixture.manager.sync(BTreeSet::new(), true).unwrap();
    fixture.manager.sync(managed, true).unwrap();
    blog
}

#[tokio::test]
async fn a_p256_certificate_keeps_serving_until_its_renewal_time() {
    let fixture = Fixture::new().await;
    let p256 = install_p256(&fixture);

    fixture.manager.reconcile_at(now()).await.unwrap();

    assert_eq!(fixture.peer_leaf(BLOG, true).await.unwrap(), p256);
    assert_eq!(curve(&p256), P256);
    assert_eq!(
        orders(&fixture),
        0,
        "a valid P-256 certificate is not renewed early"
    );
}

#[tokio::test]
async fn a_requested_renewal_replaces_a_live_p256_certificate_with_p384() {
    let fixture = Fixture::new().await;
    let p256 = install_p256(&fixture);
    let alias = fixture.peer_leaf(ALIAS, true).await.unwrap();
    let unknown = request_renewal(
        &state(&fixture),
        Some("missing.example.invalid"),
        BTreeSet::new(),
        None,
    )
    .unwrap_err();
    assert!(matches!(
        unknown.downcast_ref::<RenewalRefused>(),
        Some(RenewalRefused::UnknownHostname(_))
    ));

    let queued = request_renewal(&state(&fixture), Some(BLOG), BTreeSet::new(), None).unwrap();
    assert_eq!(queued, vec![BLOG.to_string()]);
    assert_eq!(fixture.peer_leaf(BLOG, true).await.unwrap(), p256);
    fixture.manager.reconcile_at(now()).await.unwrap();

    let renewed = fixture.peer_leaf(BLOG, true).await.unwrap();
    assert_ne!(renewed, p256);
    assert_eq!(curve(&renewed), P384);
    let bundle: CertificateBundle = read_optional(&bundle_path(&state(&fixture), BLOG))
        .unwrap()
        .unwrap();
    assert_eq!(
        KeyPair::from_pem(&bundle.key_pem).unwrap().algorithm(),
        &rcgen::PKCS_ECDSA_P384_SHA384
    );
    assert_eq!(orders(&fixture), 1, "only the requested name is renewed");
    assert_eq!(fixture.peer_leaf(ALIAS, true).await.unwrap(), alias);
    assert!(!state(&fixture).join(RENEWAL_FILE).exists());
    let status = first_status(&fixture, BLOG);
    assert!(status.last_error.is_none() && status.renew_at.is_some());
}

#[tokio::test]
async fn a_failed_requested_renewal_keeps_the_p256_certificate_and_is_not_repeated() {
    let fixture = Fixture::new().await;
    let p256 = install_p256(&fixture);
    let bundle = std::fs::read(bundle_path(&state(&fixture), BLOG)).unwrap();
    fixture.service.fail.store(true, Ordering::SeqCst);

    let mut queued = request_renewal(&state(&fixture), None, BTreeSet::new(), None).unwrap();
    queued.sort();
    assert_eq!(queued, vec![ALIAS.to_string(), BLOG.to_string()]);
    let at = now();
    fixture.manager.reconcile_at(at).await.unwrap();

    assert!(!state(&fixture).join(RENEWAL_FILE).exists());
    assert_eq!(fixture.peer_leaf(BLOG, true).await.unwrap(), p256);
    assert_eq!(
        std::fs::read(bundle_path(&state(&fixture), BLOG)).unwrap(),
        bundle
    );
    for hostname in [BLOG, ALIAS] {
        let status = first_status(&fixture, hostname);
        assert_eq!(status.retry_at, Some(at + RETRY_SECONDS));
        assert!(status.last_error.is_some());
    }

    let refused = request_renewal(&state(&fixture), Some(BLOG), BTreeSet::new(), None).unwrap_err();
    assert!(matches!(
        refused.downcast_ref::<RenewalRefused>(),
        Some(RenewalRefused::Backoff { hostname, retry_at }) if hostname == BLOG && *retry_at == at + RETRY_SECONDS
    ));
    assert_eq!(
        request_renewal(&state(&fixture), None, BTreeSet::new(), None).unwrap(),
        Vec::<String>::new(),
        "every name is still backing off"
    );
    assert!(!state(&fixture).join(RENEWAL_FILE).exists());
    assert!(!first_status(&fixture, BLOG).renewal_requested);

    fixture.service.fail.store(false, Ordering::SeqCst);
    fixture.manager.reconcile_at(at + 60).await.unwrap();
    assert_eq!(
        orders(&fixture),
        0,
        "the request was consumed with the failure"
    );
    assert_eq!(fixture.peer_leaf(BLOG, true).await.unwrap(), p256);
}

#[test]
fn a_renewal_needs_issuance_on() {
    let dir = std::env::temp_dir().join(format!("self-host-renewal-off-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let error = request_renewal(&dir, None, BTreeSet::new(), None).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<RenewalRefused>(),
        Some(RenewalRefused::Disabled)
    ));
    assert!(!dir.exists());
}

fn queued(fixture: &Fixture) -> BTreeSet<String> {
    read_optional::<RenewalRequest>(&state(fixture).join(RENEWAL_FILE))
        .unwrap()
        .unwrap_or_default()
        .hostnames
}

#[tokio::test]
async fn concurrent_renewal_requests_and_claims_lose_no_name() {
    let fixture = Fixture::new().await;
    install_p256(&fixture);
    let dir = state(&fixture);

    for _ in 0..20 {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            for hostname in [BLOG, ALIAS] {
                let (dir, barrier) = (&dir, &barrier);
                scope.spawn(move || {
                    barrier.wait();
                    request_renewal(dir, Some(hostname), BTreeSet::new(), None).unwrap();
                });
            }
        });
        assert_eq!(
            queued(&fixture),
            BTreeSet::from([ALIAS.to_string(), BLOG.to_string()])
        );
        std::fs::remove_file(dir.join(RENEWAL_FILE)).unwrap();
    }

    for _ in 0..20 {
        let barrier = std::sync::Barrier::new(2);
        std::thread::scope(|scope| {
            let (dir, barrier, manager) = (&dir, &barrier, &fixture.manager);
            scope.spawn(move || {
                barrier.wait();
                request_renewal(dir, Some(BLOG), BTreeSet::new(), None).unwrap();
            });
            scope.spawn(move || {
                barrier.wait();
                manager.take_renewal_request(true).unwrap();
            });
        });
        fixture.manager.take_renewal_request(true).unwrap();
        assert!(first_status(&fixture, BLOG).renewal_requested);
        assert!(!dir.join(RENEWAL_FILE).exists());
        fixture
            .manager
            .inner
            .statuses
            .write()
            .unwrap()
            .get_mut(BLOG)
            .unwrap()
            .renewal_requested = false;
    }
}

fn reopen(fixture: &Fixture) -> CertificateManager {
    CertificateManager::open(
        &state(fixture),
        &fixture.dir.join("cert.pem"),
        &fixture.dir.join("key.pem"),
    )
    .unwrap()
}

fn bundle_curve(fixture: &Fixture, hostname: &str) -> String {
    let bundle: CertificateBundle = read_optional(&bundle_path(&state(fixture), hostname))
        .unwrap()
        .unwrap();
    curve(pem::parse(bundle.chain_pem).unwrap().contents())
}

fn persisted_status(fixture: &Fixture, hostname: &str) -> CertificateStatus {
    read_optional::<BTreeMap<String, CertificateStatus>>(&state(fixture).join("status.json"))
        .unwrap()
        .unwrap()
        .remove(hostname)
        .unwrap()
}

#[tokio::test]
async fn a_renewal_request_survives_a_restart_before_and_after_it_is_claimed() {
    let fixture = Fixture::with_dns(Some(vec![Duration::ZERO, Duration::ZERO])).await;
    let yard = format!("yard.{ZONE}");
    fixture.manager.reconcile_at(now()).await.unwrap();
    let issued = orders(&fixture);
    let first = std::fs::read(bundle_path(&state(&fixture), &yard)).unwrap();

    request_renewal(&state(&fixture), Some(&yard), BTreeSet::new(), None).unwrap();
    let restarted = reopen(&fixture);
    restarted.reconcile_at(now()).await.unwrap();
    assert_eq!(orders(&fixture), issued + 1);
    let second = std::fs::read(bundle_path(&state(&fixture), &yard)).unwrap();
    assert_ne!(second, first);
    assert_eq!(bundle_curve(&fixture, &yard), P384);

    request_renewal(&state(&fixture), Some(&yard), BTreeSet::new(), None).unwrap();
    restarted.take_renewal_request(true).unwrap();
    drop(restarted);
    assert!(!state(&fixture).join(RENEWAL_FILE).exists());
    assert!(persisted_status(&fixture, &yard).renewal_requested);
    let restarted = reopen(&fixture);
    assert!(
        restarted
            .status()
            .iter()
            .any(|status| status.hostname == yard && status.renewal_requested)
    );
    restarted.reconcile_at(now()).await.unwrap();
    assert_eq!(orders(&fixture), issued + 2);
    assert_ne!(
        std::fs::read(bundle_path(&state(&fixture), &yard)).unwrap(),
        second
    );
    assert_eq!(bundle_curve(&fixture, &yard), P384);
    let status = persisted_status(&fixture, &yard);
    assert!(!status.renewal_requested && status.last_error.is_none());
}

#[tokio::test]
async fn a_malformed_renewal_request_is_dropped_and_scheduled_issuance_still_runs() {
    let fixture = Fixture::new().await;
    std::fs::write(state(&fixture).join(RENEWAL_FILE), b"{not json").unwrap();

    fixture.manager.reconcile_at(now()).await.unwrap();

    assert!(!state(&fixture).join(RENEWAL_FILE).exists());
    assert_eq!(orders(&fixture), 2);
    for hostname in [BLOG, ALIAS] {
        let status = first_status(&fixture, hostname);
        assert!(status.last_error.is_none() && status.renew_at.is_some());
    }
}

#[tokio::test]
async fn a_requested_wildcard_renewal_uses_dns_01_with_p384_and_cleans_up_its_record() {
    let fixture = Fixture::with_dns(Some(vec![Duration::ZERO, Duration::ZERO])).await;
    let dns = fixture.dns.as_ref().unwrap();
    let wildcard = format!("*.{ZONE}");
    let app = format!("app.{ZONE}");
    fixture.manager.set_suffix(ZONE);
    fixture.manager.reconcile_at(now()).await.unwrap();
    let before = fixture.peer_leaf(&app, true).await.unwrap();
    let writes = dns.writes.load(Ordering::SeqCst);

    assert_eq!(
        request_renewal(
            &state(&fixture),
            Some(&wildcard),
            BTreeSet::new(),
            Some(ZONE)
        )
        .unwrap(),
        vec![wildcard.clone()]
    );
    fixture.manager.reconcile_at(now()).await.unwrap();

    let after = fixture.peer_leaf(&app, true).await.unwrap();
    assert_ne!(after, before);
    assert_eq!(curve(&after), P384);
    assert_eq!(wildcard_orders(&fixture).len(), 2);
    assert!(dns.writes.load(Ordering::SeqCst) > writes);
    assert!(!dns.has(&format!("_acme-challenge.{ZONE}")));
    let status = first_status(&fixture, &wildcard);
    assert!(!status.renewal_requested && status.last_error.is_none());
}

#[tokio::test]
async fn a_name_the_daemon_no_longer_manages_is_refused_and_left_out_of_renew_all() {
    let fixture = Fixture::new().await;
    install_p256(&fixture);
    let stale = "gone.example.invalid";
    let shop = "shop.example.invalid";
    let path = state(&fixture).join("status.json");
    let mut statuses: BTreeMap<String, CertificateStatus> = read_optional(&path).unwrap().unwrap();
    statuses.insert(stale.into(), CertificateStatus::pending(stale.into()));
    atomic_json(&path, &statuses).unwrap();

    let refused =
        request_renewal(&state(&fixture), Some(stale), BTreeSet::new(), None).unwrap_err();
    let all = request_renewal(
        &state(&fixture),
        None,
        BTreeSet::from([shop.to_string()]),
        None,
    )
    .unwrap();

    assert!(matches!(
        refused.downcast_ref::<RenewalRefused>(),
        Some(RenewalRefused::UnknownHostname(hostname)) if hostname == stale
    ));
    assert_eq!(
        all,
        vec![ALIAS.to_string(), BLOG.to_string(), shop.to_string()]
    );
}

fn install_bundle(
    fixture: &Fixture,
    hostname: &str,
    algorithm: &'static rcgen::SignatureAlgorithm,
) -> Vec<u8> {
    let key = KeyPair::generate_for(algorithm).unwrap();
    let mut params = CertificateParams::new(vec![hostname.into()]).unwrap();
    params.not_before = time::OffsetDateTime::now_utc() - time::Duration::seconds(60);
    params.not_after = time::OffsetDateTime::now_utc() + time::Duration::days(90);
    let certificate = params
        .signed_by(&key, &fixture.service.ca, &fixture.service.key)
        .unwrap();
    atomic_json(
        &bundle_path(&state(fixture), hostname),
        &CertificateBundle {
            hostname: hostname.into(),
            chain_pem: format!("{}{}", certificate.pem(), fixture.service.ca.pem()),
            key_pem: key.serialize_pem(),
        },
    )
    .unwrap();
    certificate.der().to_vec()
}

fn claim_renewal(fixture: &Fixture, manager: &CertificateManager, hostname: &str) {
    request_renewal(&state(fixture), Some(hostname), BTreeSet::new(), None).unwrap();
    manager.take_renewal_request(true).unwrap();
    let status = persisted_status(fixture, hostname);
    assert!(status.renewal_requested && status.cert_sha256.is_some());
}

async fn yard_on_p256(fixture: &Fixture) -> (String, CertificateManager) {
    let yard = format!("yard.{ZONE}");
    fixture.manager.reconcile_at(now()).await.unwrap();
    install_bundle(fixture, &yard, &rcgen::PKCS_ECDSA_P256_SHA256);
    let manager = reopen(fixture);
    assert_eq!(bundle_curve(fixture, &yard), P256);
    (yard, manager)
}

#[tokio::test]
async fn a_crash_after_the_new_bundle_is_saved_does_not_order_again() {
    let fixture = Fixture::with_dns(Some(vec![Duration::ZERO, Duration::ZERO])).await;
    let (yard, manager) = yard_on_p256(&fixture).await;
    let issued = orders(&fixture);
    claim_renewal(&fixture, &manager, &yard);
    let before = persisted_status(&fixture, &yard).cert_sha256;
    install_bundle(&fixture, &yard, &rcgen::PKCS_ECDSA_P384_SHA384);
    drop(manager);

    let restarted = reopen(&fixture);
    let status = persisted_status(&fixture, &yard);
    restarted.reconcile_at(now()).await.unwrap();

    assert!(!status.renewal_requested);
    assert_ne!(status.cert_sha256, before);
    assert_eq!(orders(&fixture), issued, "the saved bundle is the renewal");
    assert_eq!(bundle_curve(&fixture, &yard), P384);
}

#[tokio::test]
async fn a_crash_before_issuance_still_renews_after_restart() {
    let fixture = Fixture::with_dns(Some(vec![Duration::ZERO, Duration::ZERO])).await;
    let (yard, manager) = yard_on_p256(&fixture).await;
    let issued = orders(&fixture);
    claim_renewal(&fixture, &manager, &yard);
    drop(manager);

    let restarted = reopen(&fixture);
    let status = persisted_status(&fixture, &yard);
    restarted.reconcile_at(now()).await.unwrap();

    assert!(status.renewal_requested);
    assert_eq!(orders(&fixture), issued + 1);
    assert_eq!(bundle_curve(&fixture, &yard), P384);
    assert!(!persisted_status(&fixture, &yard).renewal_requested);
}

#[tokio::test]
async fn a_status_without_a_digest_keeps_a_queued_renewal() {
    let fixture = Fixture::with_dns(Some(vec![Duration::ZERO, Duration::ZERO])).await;
    let (yard, manager) = yard_on_p256(&fixture).await;
    drop(manager);
    let issued = orders(&fixture);
    let path = state(&fixture).join("status.json");
    let mut statuses: BTreeMap<String, CertificateStatus> = read_optional(&path).unwrap().unwrap();
    for status in statuses.values_mut() {
        status.cert_sha256 = None;
    }
    atomic_json(&path, &statuses).unwrap();
    request_renewal(&state(&fixture), Some(&yard), BTreeSet::new(), None).unwrap();

    let restarted = reopen(&fixture);
    restarted.reconcile_at(now()).await.unwrap();

    assert_eq!(orders(&fixture), issued + 1);
    assert_eq!(bundle_curve(&fixture, &yard), P384);
}

#[tokio::test]
async fn a_claimed_renewal_without_a_digest_survives_a_restart() {
    let fixture = Fixture::with_dns(Some(vec![Duration::ZERO, Duration::ZERO])).await;
    let (yard, manager) = yard_on_p256(&fixture).await;
    let issued = orders(&fixture);
    claim_renewal(&fixture, &manager, &yard);
    drop(manager);
    let path = state(&fixture).join("status.json");
    let mut statuses: BTreeMap<String, CertificateStatus> = read_optional(&path).unwrap().unwrap();
    for status in statuses.values_mut() {
        status.cert_sha256 = None;
    }
    atomic_json(&path, &statuses).unwrap();
    assert!(!state(&fixture).join(RENEWAL_FILE).exists());

    let restarted = reopen(&fixture);
    let status = persisted_status(&fixture, &yard);
    restarted.reconcile_at(now()).await.unwrap();

    assert!(status.renewal_requested);
    assert_eq!(orders(&fixture), issued + 1);
    assert_eq!(bundle_curve(&fixture, &yard), P384);
    assert!(!persisted_status(&fixture, &yard).renewal_requested);
}
