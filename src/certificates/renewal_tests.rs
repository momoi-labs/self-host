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
    let unknown = request_renewal(&state(&fixture), Some("missing.example.invalid")).unwrap_err();
    assert!(matches!(
        unknown.downcast_ref::<RenewalRefused>(),
        Some(RenewalRefused::UnknownHostname(_))
    ));

    let queued = request_renewal(&state(&fixture), Some(BLOG)).unwrap();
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

    let mut queued = request_renewal(&state(&fixture), None).unwrap();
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
    let error = request_renewal(&dir, None).unwrap_err();
    assert!(matches!(
        error.downcast_ref::<RenewalRefused>(),
        Some(RenewalRefused::Disabled)
    ));
    assert!(!dir.exists());
}
