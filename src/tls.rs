use std::path::{Path, PathBuf};

use rcgen::{
    BasicConstraints, CertificateParams, DistinguishedName, DnType, IsCa, KeyPair, KeyUsagePurpose,
    SanType,
};
use sha2::{Digest, Sha256};
use time::{Duration, OffsetDateTime};
use x509_parser::{extensions::ParsedExtension, parse_x509_certificate};

use crate::paths;

#[derive(Debug)]
pub enum TlsError {
    CertGenerationFailed(String),
    ConfigWrite(String),
    ExistingCertificates(String),
}

impl std::fmt::Display for TlsError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            TlsError::CertGenerationFailed(msg) => {
                write!(f, "certificate generation failed: {msg}")
            }
            TlsError::ConfigWrite(msg) => write!(f, "failed to write TLS config: {msg}"),
            TlsError::ExistingCertificates(msg) => {
                write!(f, "existing TLS certificates are inconsistent: {msg}")
            }
        }
    }
}

impl std::error::Error for TlsError {}

pub fn certs_dir() -> PathBuf {
    paths::platform_config_dir().join("certs")
}

pub fn cert_path() -> PathBuf {
    certs_dir().join("cert.pem")
}

pub fn key_path() -> PathBuf {
    certs_dir().join("key.pem")
}

pub fn ca_cert_path() -> PathBuf {
    certs_dir().join("ca.pem")
}

pub fn ca_key_path() -> PathBuf {
    certs_dir().join("ca-key.pem")
}

fn create_private_file(path: &Path) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn write_all_synced(file: &mut std::fs::File, path: &Path, contents: &str) -> Result<(), TlsError> {
    std::io::Write::write_all(file, contents.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(|e| TlsError::ConfigWrite(format!("write {}: {e}", path.display())))
}

fn write_private_key(path: &Path, pem: &str) -> Result<(), TlsError> {
    let mut file = create_private_file(path)
        .map_err(|e| TlsError::ConfigWrite(format!("create {}: {e}", path.display())))?;
    write_all_synced(&mut file, path, pem)
}

fn generate_key(what: &str) -> Result<KeyPair, TlsError> {
    KeyPair::generate_for(&rcgen::PKCS_ECDSA_P384_SHA384)
        .map_err(|e| TlsError::CertGenerationFailed(format!("generate {what} key: {e}")))
}

fn parse_certificate(path: &Path) -> Result<CertificateParams, TlsError> {
    let pem = std::fs::read_to_string(path).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot read {}: {e}", path.display()))
    })?;
    CertificateParams::from_ca_cert_pem(&pem).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot parse {}: {e}", path.display()))
    })
}

fn certificate_der(path: &Path) -> Result<Vec<u8>, TlsError> {
    let pem = std::fs::read(path).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot read {}: {e}", path.display()))
    })?;
    pem::parse(pem).map(|pem| pem.into_contents()).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot parse {}: {e}", path.display()))
    })
}

fn certificate_has_authority_key_identifier(path: &Path) -> Result<bool, TlsError> {
    let der = certificate_der(path)?;
    let (_, certificate) = parse_x509_certificate(&der).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot inspect {}: {e}", path.display()))
    })?;
    Ok(certificate.iter_extensions().any(|extension| {
        matches!(
            extension.parsed_extension(),
            ParsedExtension::AuthorityKeyIdentifier(_)
        )
    }))
}

fn validate_key_matches_certificate(
    dir: &Path,
    lookup_backup: Option<&str>,
    key: &Path,
    certificate_spki: &[u8],
) -> Result<(), TlsError> {
    let pem = std::fs::read_to_string(key).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot read {}: {e}", key.display()))
    })?;
    let key_pair = KeyPair::from_pem(&pem).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot parse {}: {e}", key.display()))
    })?;
    if key_pair.public_key_der() != certificate_spki {
        return Err(inconsistent(
            dir,
            lookup_backup,
            format!("{} does not match its certificate", key.display()),
            "; run 'self-host reset' to generate a consistent certificate set",
        ));
    }
    Ok(())
}

fn inconsistent(
    dir: &Path,
    lookup_backup: Option<&str>,
    problem: String,
    reset_hint: &str,
) -> TlsError {
    let backup = lookup_backup.and_then(|dns_suffix| rotation_backup(dir, dns_suffix));
    TlsError::ExistingCertificates(match backup {
        Some(backup) => format!(
            "{problem}; a LAN rotation left the previous set in {}: stop the Platform and copy {} from there into {}",
            backup.display(),
            LAN_FILES.join(", "),
            dir.display()
        ),
        None => format!("{problem}{reset_hint}"),
    })
}

fn rotation_backup(dir: &Path, dns_suffix: &str) -> Option<PathBuf> {
    let marker = sibling(dir, ROTATION_MARKER).ok()?;
    if let Ok(recorded) = std::fs::read_to_string(&marker)
        && let Some(recorded) = recorded.strip_suffix('\n')
    {
        let candidate = PathBuf::from(recorded);
        if is_backup_sibling(dir, &candidate) && is_complete_backup(&candidate, dns_suffix) {
            return Some(candidate);
        }
    }
    std::fs::read_dir(dir.parent()?)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            Some((backup_stamp(dir, &path)?, path))
        })
        .filter(|(_, path)| is_complete_backup(path, dns_suffix))
        .max_by_key(|(stamp, _)| *stamp)
        .map(|(_, path)| path)
}

fn backup_stamp(dir: &Path, candidate: &Path) -> Option<i128> {
    if candidate.parent() != dir.parent() {
        return None;
    }
    let prefix = format!("{}.{BACKUP_PREFIX}", dir.file_name()?.to_string_lossy());
    let stamp = candidate
        .file_name()?
        .to_str()?
        .strip_prefix(&prefix)?
        .parse::<i128>()
        .ok()?;
    sibling(dir, &format!("{BACKUP_PREFIX}{stamp}"))
        .is_ok_and(|expected| expected.as_os_str() == candidate.as_os_str())
        .then_some(stamp)
}

fn is_backup_sibling(dir: &Path, candidate: &Path) -> bool {
    backup_stamp(dir, candidate).is_some()
}

fn is_complete_backup(candidate: &Path, dns_suffix: &str) -> bool {
    std::fs::symlink_metadata(candidate).is_ok_and(|meta| meta.file_type().is_dir())
        && LAN_FILES.iter().all(|name| {
            std::fs::symlink_metadata(candidate.join(name))
                .is_ok_and(|meta| meta.file_type().is_file())
        })
        && verify_certificates_in(candidate, dns_suffix, false).is_ok()
}

fn reject_symlinks(dir: &Path) -> Result<(), TlsError> {
    let marker = sibling(dir, ROTATION_MARKER).ok();
    for path in std::iter::once(dir.to_path_buf())
        .chain(LAN_FILES.map(|name| dir.join(name)))
        .chain(marker)
    {
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.file_type().is_symlink()) {
            return Err(TlsError::ExistingCertificates(format!(
                "{} is a symlink; LAN certificate files must be regular files",
                path.display()
            )));
        }
    }
    Ok(())
}

fn validate_certificates_in(dir: &Path, dns_suffix: &str) -> Result<(), TlsError> {
    check_certificates_in(dir, dns_suffix)?;
    secure_certificates_in(dir)
}

fn check_certificates_in(dir: &Path, dns_suffix: &str) -> Result<(), TlsError> {
    verify_certificates_in(dir, dns_suffix, true)
}

fn verify_certificates_in(
    dir: &Path,
    dns_suffix: &str,
    lookup_backup: bool,
) -> Result<(), TlsError> {
    let lookup = lookup_backup.then_some(dns_suffix);
    reject_symlinks(dir)?;
    let ca_cert = dir.join("ca.pem");
    let ca_key = dir.join("ca-key.pem");
    let cert = dir.join("cert.pem");
    let key = dir.join("key.pem");
    let paths = [&ca_cert, &ca_key, &cert, &key];
    let existing = paths.iter().filter(|path| path.exists()).count();
    if existing != paths.len() {
        return Err(inconsistent(
            dir,
            lookup,
            format!("found {existing} of 4 required files"),
            "; run 'self-host reset' before creating a new CA",
        ));
    }

    let parse = |path: &Path| {
        parse_certificate(path).map_err(|error| match error {
            TlsError::ExistingCertificates(problem) => inconsistent(dir, lookup, problem, ""),
            other => other,
        })
    };
    let _ = parse(&ca_cert)?;
    let leaf = parse(&cert)?;
    if !certificate_has_authority_key_identifier(&cert)? {
        return Err(inconsistent(
            dir,
            lookup,
            "cert.pem has no Authority Key Identifier".into(),
            "; run 'self-host reset' to prevent ambiguity with an older CA",
        ));
    }
    let expected = [dns_suffix.to_string(), format!("*.{dns_suffix}")];
    for expected_name in expected {
        let present = leaf.subject_alt_names.iter().any(|name| match name {
            SanType::DnsName(name) => name.as_str() == expected_name,
            _ => false,
        });
        if !present {
            return Err(TlsError::ExistingCertificates(format!(
                "cert.pem does not cover '{expected_name}'; use the original DNS Suffix or run 'self-host reset'"
            )));
        }
    }

    let ca_der = certificate_der(&ca_cert)?;
    let leaf_der = certificate_der(&cert)?;
    let (_, ca_x509) = parse_x509_certificate(&ca_der)
        .map_err(|e| TlsError::ExistingCertificates(format!("cannot verify ca.pem: {e}")))?;
    let (_, leaf_x509) = parse_x509_certificate(&leaf_der)
        .map_err(|e| TlsError::ExistingCertificates(format!("cannot verify cert.pem: {e}")))?;
    ca_x509.verify_signature(None).map_err(|e| {
        TlsError::ExistingCertificates(format!("ca.pem is not self-signed correctly: {e}"))
    })?;
    leaf_x509
        .verify_signature(Some(ca_x509.public_key()))
        .map_err(|e| {
            inconsistent(
                dir,
                lookup,
                format!("cert.pem was not signed by ca.pem: {e}"),
                "",
            )
        })?;
    validate_key_matches_certificate(dir, lookup, &ca_key, ca_x509.public_key().raw)?;
    validate_key_matches_certificate(dir, lookup, &key, leaf_x509.public_key().raw)
}

fn secure_certificates_in(dir: &Path) -> Result<(), TlsError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        for path in [dir.join("ca-key.pem"), dir.join("key.pem")] {
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600))
                .map_err(|e| TlsError::ConfigWrite(format!("secure {}: {e}", path.display())))?;
        }
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| TlsError::ConfigWrite(format!("secure {}: {e}", dir.display())))?;
    }
    Ok(())
}

fn unfinished_rotation(dir: &Path, dns_suffix: &str, marker: &Path) -> TlsError {
    let recovery = match rotation_backup(dir, dns_suffix) {
        Some(backup) => format!(
            "stop the Platform and copy {} from {} into {}",
            LAN_FILES.join(", "),
            backup.display(),
            dir.display()
        ),
        None => "no backup was found; stop the Platform".into(),
    };
    TlsError::ExistingCertificates(format!(
        "{} shows that a LAN rotation did not finish: {recovery}, or check that the files in {} are consistent and remove {}",
        marker.display(),
        dir.display(),
        marker.display()
    ))
}

pub fn check_certificates_for_serve_in(dir: &Path, dns_suffix: &str) -> Result<(), TlsError> {
    reject_symlinks(dir)?;
    let marker = sibling(dir, ROTATION_MARKER)?;
    if std::fs::symlink_metadata(&marker).is_ok() {
        return Err(unfinished_rotation(dir, dns_suffix, &marker));
    }
    check_certificates_in(dir, dns_suffix)
}

pub fn validate_certificates_for_serve_in(dir: &Path, dns_suffix: &str) -> Result<(), TlsError> {
    check_certificates_for_serve_in(dir, dns_suffix)?;
    secure_certificates_in(dir)
}

pub fn validate_certificates_for_serve(dns_suffix: &str) -> Result<(), TlsError> {
    validate_certificates_for_serve_in(&certs_dir(), dns_suffix)
}

pub fn validate_certificates(dns_suffix: &str) -> Result<(), TlsError> {
    validate_certificates_in(&certs_dir(), dns_suffix)
}

pub fn generate_certificates(dns_suffix: &str) -> Result<(), TlsError> {
    generate_certificates_in(&certs_dir(), dns_suffix)
}

pub fn generate_certificates_in(dir: &Path, dns_suffix: &str) -> Result<(), TlsError> {
    reject_symlinks(dir)?;
    std::fs::create_dir_all(dir)
        .map_err(|e| TlsError::ConfigWrite(format!("create certs directory: {e}")))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| TlsError::ConfigWrite(format!("secure certs directory: {e}")))?;
    }

    let ca_key_path = dir.join("ca-key.pem");
    let ca_cert_file = dir.join("ca.pem");
    let key = dir.join("key.pem");
    let cert = dir.join("cert.pem");

    if [&ca_key_path, &ca_cert_file, &key, &cert]
        .iter()
        .any(|path| path.exists())
    {
        return validate_certificates_in(dir, dns_suffix);
    }

    let now = OffsetDateTime::now_utc();
    let ten_years = Duration::days(365 * 10);

    let ca_key = generate_key("CA")?;

    let mut ca_params = CertificateParams::default();
    let mut ca_dn = DistinguishedName::new();
    ca_dn.push(DnType::CommonName, "Self-Host LAN CA");
    ca_params.distinguished_name = ca_dn;
    ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
    ca_params.not_before = now;
    ca_params.not_after = now + ten_years;

    let ca_cert = ca_params
        .self_signed(&ca_key)
        .map_err(|e| TlsError::CertGenerationFailed(format!("generate CA cert: {e}")))?;

    write_synced(&ca_cert_file, &ca_cert.pem())?;
    write_private_key(&ca_key_path, &ca_key.serialize_pem())?;

    write_leaf(dir, dns_suffix, &ca_cert, &ca_key, now)
}

pub(crate) fn reissue_leaf_in(dir: &Path, dns_suffix: &str) -> Result<(), TlsError> {
    let read = |name: &str| {
        std::fs::read_to_string(dir.join(name))
            .map_err(|e| TlsError::ExistingCertificates(format!("read {name}: {e}")))
    };
    let ca_key = KeyPair::from_pem(&read("ca-key.pem")?)
        .map_err(|e| TlsError::ExistingCertificates(format!("parse ca-key.pem: {e}")))?;
    let ca_cert = CertificateParams::from_ca_cert_pem(&read("ca.pem")?)
        .and_then(|params| params.self_signed(&ca_key))
        .map_err(|e| TlsError::ExistingCertificates(format!("parse ca.pem: {e}")))?;
    write_leaf(
        dir,
        dns_suffix,
        &ca_cert,
        &ca_key,
        OffsetDateTime::now_utc(),
    )?;
    validate_certificates_in(dir, dns_suffix)
}

fn write_leaf(
    dir: &Path,
    dns_suffix: &str,
    ca_cert: &rcgen::Certificate,
    ca_key: &KeyPair,
    now: OffsetDateTime,
) -> Result<(), TlsError> {
    let ten_years = Duration::days(365 * 10);
    let key = dir.join("key.pem");
    let cert = dir.join("cert.pem");
    let mut cert_params = CertificateParams::default();
    let mut dn = DistinguishedName::new();
    dn.push(DnType::CommonName, format!("*.{}", dns_suffix));
    cert_params.distinguished_name = dn;

    let wildcard_name = format!("*.{}", dns_suffix);
    cert_params.subject_alt_names = vec![
        SanType::DnsName(wildcard_name.try_into().unwrap()),
        SanType::DnsName(dns_suffix.to_string().try_into().unwrap()),
    ];
    cert_params.not_before = now;
    cert_params.not_after = now + ten_years;
    cert_params.use_authority_key_identifier_extension = true;

    let cert_key = generate_key("cert")?;
    let cert_obj = cert_params
        .signed_by(&cert_key, ca_cert, ca_key)
        .map_err(|e| TlsError::CertGenerationFailed(format!("sign cert: {e}")))?;

    let staged_key = dir.join("key.pem.new");
    let staged_cert = dir.join("cert.pem.new");
    let _ = std::fs::remove_file(&staged_key);
    let _ = std::fs::remove_file(&staged_cert);
    write_private_key(&staged_key, &cert_key.serialize_pem())?;
    write_synced(&staged_cert, &cert_obj.pem())?;
    for (staged, target) in [(&staged_key, &key), (&staged_cert, &cert)] {
        std::fs::rename(staged, target)
            .map_err(|e| TlsError::ConfigWrite(format!("move {}: {e}", target.display())))?;
    }
    sync_dir(dir)
}

fn write_synced(path: &Path, contents: &str) -> Result<(), TlsError> {
    let mut file = std::fs::File::create(path)
        .map_err(|e| TlsError::ConfigWrite(format!("create {}: {e}", path.display())))?;
    write_all_synced(&mut file, path, contents)
}

fn sync_dir(dir: &Path) -> Result<(), TlsError> {
    std::fs::File::open(dir)
        .and_then(|dir| dir.sync_all())
        .map_err(|e| TlsError::ConfigWrite(format!("sync {}: {e}", dir.display())))
}

const LAN_FILES: [&str; 4] = ["ca.pem", "ca-key.pem", "cert.pem", "key.pem"];
const BACKUP_PREFIX: &str = "before-rotation-";
const ROTATION_MARKER: &str = "rotation-in-progress";

#[derive(Debug)]
pub struct LanRotation {
    pub old_ca_fingerprint: String,
    pub new_ca_fingerprint: String,
    pub backup: PathBuf,
}

pub fn ca_sha256_fingerprint_in(dir: &Path) -> Result<String, TlsError> {
    let ca = std::fs::read(dir.join("ca.pem"))
        .map_err(|e| TlsError::ExistingCertificates(format!("cannot read ca.pem: {e}")))?;
    ca_sha256_fingerprint_from_pem(&ca)
}

pub fn rotate_lan_in(
    dir: &Path,
    dns_suffix: &str,
    include_ca: bool,
) -> Result<LanRotation, TlsError> {
    rotate_lan_with_stamp(
        dir,
        dns_suffix,
        include_ca,
        OffsetDateTime::now_utc().unix_timestamp_nanos(),
    )
}

fn rotate_lan_with_stamp(
    dir: &Path,
    dns_suffix: &str,
    include_ca: bool,
    stamp: i128,
) -> Result<LanRotation, TlsError> {
    validate_certificates_for_serve_in(dir, dns_suffix)?;
    let old_ca_fingerprint = ca_sha256_fingerprint_in(dir)?;
    let parent = dir
        .parent()
        .ok_or_else(|| TlsError::ConfigWrite(format!("{} has no parent", dir.display())))?;
    let backup = sibling(dir, &format!("{BACKUP_PREFIX}{stamp}"))?;
    let backup_tmp = sibling(dir, &format!("rotation-backup-tmp-{stamp}"))?;
    let staging = sibling(dir, &format!("rotation-staging-{stamp}"))?;
    create_private_dir(&backup_tmp)?;
    let backed_up = failpoint("backup")
        .and_then(|()| copy_lan_files(dir, &backup_tmp))
        .and_then(|()| verify_certificates_in(&backup_tmp, dns_suffix, false))
        .and_then(|()| {
            if std::fs::symlink_metadata(&backup).is_ok() {
                return Err(TlsError::ConfigWrite(format!(
                    "{} already exists",
                    backup.display()
                )));
            }
            std::fs::rename(&backup_tmp, &backup)
                .map_err(|e| TlsError::ConfigWrite(format!("move {}: {e}", backup.display())))
        });
    if let Err(error) = backed_up {
        let _ = std::fs::remove_dir_all(&backup_tmp);
        return Err(error);
    }
    let prepared = failpoint("backup-sync")
        .and_then(|()| sync_dir(parent))
        .and_then(|()| failpoint("staging-dir"))
        .and_then(|()| create_private_dir(&staging));
    if let Err(error) = prepared {
        let _ = std::fs::remove_dir_all(&backup);
        return Err(error);
    }
    let staged = if include_ca {
        generate_certificates_in(&staging, dns_suffix)
            .and_then(|()| validate_certificates_in(&staging, dns_suffix))
    } else {
        copy_lan_files(dir, &staging).and_then(|()| reissue_leaf_in(&staging, dns_suffix))
    };
    if let Err(error) = staged {
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&backup);
        return Err(error);
    }

    let marker = sibling(dir, ROTATION_MARKER)?;
    if std::fs::symlink_metadata(&marker).is_ok() {
        let _ = std::fs::remove_dir_all(&staging);
        let _ = std::fs::remove_dir_all(&backup);
        return Err(unfinished_rotation(dir, dns_suffix, &marker));
    }
    let staged_marker = sibling(dir, &format!("rotation-marker-{stamp}"))?;
    if let Err(failure) = create_rotation_marker(&marker, &staged_marker, &backup, parent) {
        let _ = std::fs::remove_dir_all(&staging);
        let error = match failure {
            MarkerFailure::Exists => {
                let _ = std::fs::remove_dir_all(&backup);
                return Err(unfinished_rotation(dir, dns_suffix, &marker));
            }
            MarkerFailure::NotCreated(error) => error,
            MarkerFailure::Partial(error) => {
                if let Err(unmark) =
                    failpoint("unmark").and_then(|()| clear_marker(&marker, parent))
                {
                    return Err(TlsError::ConfigWrite(format!(
                        "{error}; removing the partial {} also failed: {unmark}; the certificates in {} were not changed and the previous set is still in {}; remove {} before starting the Platform",
                        marker.display(),
                        dir.display(),
                        backup.display(),
                        marker.display()
                    )));
                }
                error
            }
        };
        let _ = std::fs::remove_dir_all(&backup);
        return Err(error);
    }
    let replaced =
        replace_lan_files(&staging, dir).and_then(|()| validate_certificates_in(dir, dns_suffix));
    let _ = std::fs::remove_dir_all(&staging);
    if let Err(error) = replaced {
        if let Err(rollback) = failpoint("rollback").and_then(|()| copy_lan_files(&backup, dir)) {
            return Err(TlsError::ConfigWrite(format!(
                "{error}; restoring the previous set also failed: {rollback}; stop the Platform and copy {} from {} into {} by hand",
                LAN_FILES.join(", "),
                backup.display(),
                dir.display()
            )));
        }
        let _ = clear_marker(&marker, parent);
        return Err(error);
    }
    let new_ca_fingerprint = ca_sha256_fingerprint_in(dir)?;
    if let Err(error) = failpoint("clear").and_then(|()| clear_marker(&marker, parent)) {
        return Err(TlsError::ConfigWrite(format!(
            "the new certificates in {} are valid (old CA SHA-256 {old_ca_fingerprint}, new CA SHA-256 {new_ca_fingerprint}) and the previous set is in {}, but {error}; remove {} before starting the Platform",
            dir.display(),
            backup.display(),
            marker.display()
        )));
    }
    Ok(LanRotation {
        old_ca_fingerprint,
        new_ca_fingerprint,
        backup,
    })
}

enum MarkerFailure {
    Exists,
    NotCreated(TlsError),
    Partial(TlsError),
}

fn create_rotation_marker(
    marker: &Path,
    staged: &Path,
    backup: &Path,
    parent: &Path,
) -> Result<(), MarkerFailure> {
    let mut file = create_private_file(staged).map_err(|e| {
        MarkerFailure::NotCreated(TlsError::ConfigWrite(format!(
            "create {}: {e}",
            staged.display()
        )))
    })?;
    let written = failpoint("marker")
        .and_then(|()| write_all_synced(&mut file, staged, &format!("{}\n", backup.display())));
    let linked = written.map_err(MarkerFailure::NotCreated).and_then(|()| {
        std::fs::hard_link(staged, marker).map_err(|e| match e.kind() {
            std::io::ErrorKind::AlreadyExists => MarkerFailure::Exists,
            _ => MarkerFailure::NotCreated(TlsError::ConfigWrite(format!(
                "create {}: {e}",
                marker.display()
            ))),
        })
    });
    let _ = std::fs::remove_file(staged);
    linked?;
    failpoint("marker-sync")
        .and_then(|()| sync_dir(parent))
        .map_err(MarkerFailure::Partial)
}

fn clear_marker(marker: &Path, parent: &Path) -> Result<(), TlsError> {
    std::fs::remove_file(marker)
        .map_err(|e| TlsError::ConfigWrite(format!("remove {}: {e}", marker.display())))?;
    sync_dir(parent)
}

#[cfg(test)]
thread_local! {
    static FAILPOINTS: std::cell::RefCell<Vec<&'static str>> = const { std::cell::RefCell::new(Vec::new()) };
}

#[cfg(test)]
fn failpoint(name: &str) -> Result<(), TlsError> {
    if FAILPOINTS.with(|points| points.borrow().contains(&name)) {
        return Err(TlsError::ConfigWrite(format!("{name} interrupted")));
    }
    Ok(())
}

#[cfg(not(test))]
fn failpoint(_: &str) -> Result<(), TlsError> {
    Ok(())
}

fn sibling(dir: &Path, suffix: &str) -> Result<PathBuf, TlsError> {
    let name = dir
        .file_name()
        .ok_or_else(|| TlsError::ConfigWrite(format!("{} has no name", dir.display())))?
        .to_string_lossy();
    Ok(dir.with_file_name(format!("{name}.{suffix}")))
}

fn create_private_dir(path: &Path) -> Result<(), TlsError> {
    let mut builder = std::fs::DirBuilder::new();
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder
        .create(path)
        .map_err(|e| TlsError::ConfigWrite(format!("create {}: {e}", path.display())))
}

fn copy_lan_files(from: &Path, to: &Path) -> Result<(), TlsError> {
    for name in LAN_FILES {
        let staged = to.join(format!("{name}.new"));
        let _ = std::fs::remove_file(&staged);
        let contents = std::fs::read_to_string(from.join(name))
            .map_err(|e| TlsError::ConfigWrite(format!("read {name}: {e}")))?;
        if name.ends_with("key.pem") {
            write_private_key(&staged, &contents)?;
        } else {
            write_synced(&staged, &contents)?;
        }
        std::fs::rename(&staged, to.join(name))
            .map_err(|e| TlsError::ConfigWrite(format!("move {name}: {e}")))?;
    }
    sync_dir(to)
}

fn replace_lan_files(from: &Path, to: &Path) -> Result<(), TlsError> {
    for (index, name) in LAN_FILES.into_iter().enumerate() {
        if index == 2 {
            failpoint("replace")?;
        }
        std::fs::rename(from.join(name), to.join(name))
            .map_err(|e| TlsError::ConfigWrite(format!("move {name}: {e}")))?;
    }
    sync_dir(to)
}

pub fn ca_sha256_fingerprint() -> Result<String, TlsError> {
    let ca = std::fs::read(ca_cert_path())
        .map_err(|e| TlsError::ExistingCertificates(format!("cannot read ca.pem: {e}")))?;
    ca_sha256_fingerprint_from_pem(&ca)
}

pub fn ca_sha256_fingerprint_from_pem(ca: &[u8]) -> Result<String, TlsError> {
    let ca = pem::parse(ca)
        .map_err(|e| TlsError::ExistingCertificates(format!("cannot parse CA certificate: {e}")))?;
    Ok(Sha256::digest(ca.contents())
        .iter()
        .map(|byte| format!("{byte:02X}"))
        .collect::<Vec<_>>()
        .join(":"))
}

pub fn validate_public_ca(ca: &[u8]) -> Result<(), TlsError> {
    let pem = pem::parse(ca)
        .map_err(|e| TlsError::ExistingCertificates(format!("cannot parse CA certificate: {e}")))?;
    let (_, certificate) = parse_x509_certificate(pem.contents()).map_err(|e| {
        TlsError::ExistingCertificates(format!("cannot inspect CA certificate: {e}"))
    })?;
    let is_ca = certificate
        .basic_constraints()
        .map_err(|e| TlsError::ExistingCertificates(format!("invalid CA constraints: {e}")))?
        .is_some_and(|constraints| constraints.value.ca);
    if !is_ca {
        return Err(TlsError::ExistingCertificates(
            "downloaded certificate is not a CA".into(),
        ));
    }
    certificate.verify_signature(None).map_err(|e| {
        TlsError::ExistingCertificates(format!("CA certificate is not self-signed correctly: {e}"))
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repeated_generation_keeps_the_ca() {
        let dir =
            std::env::temp_dir().join(format!("self-host-tls-stability-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        generate_certificates_in(&dir, "home.lan").unwrap();
        let first_ca = std::fs::read(dir.join("ca.pem")).unwrap();
        generate_certificates_in(&dir, "home.lan").unwrap();
        let second_ca = std::fs::read(dir.join("ca.pem")).unwrap();

        std::fs::remove_dir_all(&dir).unwrap();

        assert_eq!(first_ca, second_ca, "a repeated init replaced the CA");
    }

    #[test]
    fn generated_leaf_covers_the_suffix_and_its_wildcard() {
        let dir = std::env::temp_dir().join(format!("self-host-tls-names-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        generate_certificates_in(&dir, "home.lan").unwrap();
        validate_certificates_in(&dir, "home.lan").unwrap();
        let has_authority_key_identifier =
            certificate_has_authority_key_identifier(&dir.join("cert.pem")).unwrap();
        let mismatch = validate_certificates_in(&dir, "test.lan").unwrap_err();

        std::fs::remove_dir_all(&dir).unwrap();
        assert!(has_authority_key_identifier);
        assert!(mismatch.to_string().contains("does not cover"));
    }

    #[test]
    fn validation_rejects_a_ca_that_did_not_sign_the_leaf() {
        let first = std::env::temp_dir().join(format!("self-host-tls-ca-a-{}", std::process::id()));
        let second =
            std::env::temp_dir().join(format!("self-host-tls-ca-b-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&first);
        let _ = std::fs::remove_dir_all(&second);
        generate_certificates_in(&first, "home.lan").unwrap();
        generate_certificates_in(&second, "home.lan").unwrap();
        std::fs::copy(second.join("ca.pem"), first.join("ca.pem")).unwrap();

        let error = validate_certificates_in(&first, "home.lan").unwrap_err();

        std::fs::remove_dir_all(&first).unwrap();
        std::fs::remove_dir_all(&second).unwrap();
        assert!(error.to_string().contains("not signed by ca.pem"));
    }

    #[cfg(unix)]
    #[test]
    fn generated_private_keys_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let dir = std::env::temp_dir().join(format!("self-host-tls-mode-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        generate_certificates_in(&dir, "home.lan").unwrap();

        assert_eq!(
            std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
            0o700
        );
        for name in ["ca-key.pem", "key.pem"] {
            assert_eq!(
                std::fs::metadata(dir.join(name))
                    .unwrap()
                    .permissions()
                    .mode()
                    & 0o777,
                0o600
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    fn curve(path: &Path) -> String {
        let der = certificate_der(path).unwrap();
        let (_, certificate) = parse_x509_certificate(&der).unwrap();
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

    const P384: &str = "1.3.132.0.34";
    const P256: &str = "1.2.840.10045.3.1.7";

    fn fresh_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("self-host-tls-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn write_p256_set(dir: &Path, dns_suffix: &str) {
        std::fs::create_dir_all(dir).unwrap();
        let ca_key = KeyPair::generate().unwrap();
        let mut ca_params = CertificateParams::default();
        ca_params
            .distinguished_name
            .push(DnType::CommonName, "Self-Host LAN CA");
        ca_params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        ca_params.key_usages = vec![KeyUsagePurpose::KeyCertSign, KeyUsagePurpose::CrlSign];
        let ca = ca_params.self_signed(&ca_key).unwrap();
        let leaf_key = KeyPair::generate().unwrap();
        let mut leaf_params =
            CertificateParams::new(vec![format!("*.{dns_suffix}"), dns_suffix.into()]).unwrap();
        leaf_params.use_authority_key_identifier_extension = true;
        let leaf = leaf_params.signed_by(&leaf_key, &ca, &ca_key).unwrap();
        std::fs::write(dir.join("ca.pem"), ca.pem()).unwrap();
        std::fs::write(dir.join("ca-key.pem"), ca_key.serialize_pem()).unwrap();
        std::fs::write(dir.join("cert.pem"), leaf.pem()).unwrap();
        std::fs::write(dir.join("key.pem"), leaf_key.serialize_pem()).unwrap();
    }

    fn read_set(dir: &Path) -> Vec<Vec<u8>> {
        LAN_FILES
            .iter()
            .map(|name| std::fs::read(dir.join(name)).unwrap())
            .collect()
    }

    #[cfg(unix)]
    fn mode(path: &Path) -> u32 {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(path).unwrap().permissions().mode() & 0o777
    }

    #[test]
    fn fresh_generation_uses_p384_for_the_ca_and_the_leaf() {
        let dir = fresh_dir("p384");
        generate_certificates_in(&dir, "home.lan").unwrap();
        validate_certificates_in(&dir, "home.lan").unwrap();
        let curves = [curve(&dir.join("ca.pem")), curve(&dir.join("cert.pem"))];
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(curves, [P384, P384]);
    }

    #[test]
    fn a_p256_set_still_validates_and_reissues_a_p384_leaf_under_the_same_ca() {
        let dir = fresh_dir("p256");
        write_p256_set(&dir, "home.lan");
        validate_certificates_in(&dir, "home.lan").unwrap();
        generate_certificates_in(&dir, "home.lan").unwrap();
        let ca = ca_sha256_fingerprint_in(&dir).unwrap();

        reissue_leaf_in(&dir, "home.lan").unwrap();

        let curves = [curve(&dir.join("ca.pem")), curve(&dir.join("cert.pem"))];
        let after = ca_sha256_fingerprint_in(&dir).unwrap();
        let leftovers = ["cert.pem.new", "key.pem.new"].map(|name| dir.join(name).exists());
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(curves, [P256, P384]);
        assert_eq!(ca, after);
        assert_eq!(leftovers, [false, false]);
    }

    #[test]
    fn leaf_rotation_keeps_the_ca_and_backs_up_the_previous_set() {
        let dir = fresh_dir("rotate-leaf");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        let rotation = rotate_lan_in(&dir, "home.lan", false).unwrap();

        let backed_up = read_set(&rotation.backup);
        let curves = [curve(&dir.join("ca.pem")), curve(&dir.join("cert.pem"))];
        #[cfg(unix)]
        let modes = [
            mode(&rotation.backup),
            mode(&rotation.backup.join("ca-key.pem")),
            mode(&rotation.backup.join("key.pem")),
        ];
        validate_certificates_in(&rotation.backup, "home.lan").unwrap();
        validate_certificates_in(&dir, "home.lan").unwrap();
        let after = read_set(&dir);
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&rotation.backup).unwrap();
        assert_eq!(backed_up, before);
        assert_eq!(rotation.old_ca_fingerprint, rotation.new_ca_fingerprint);
        assert_eq!(curves, [P256, P384]);
        assert_eq!(after[..2], before[..2]);
        assert_ne!(after[2], before[2]);
        #[cfg(unix)]
        assert_eq!(modes, [0o700, 0o600, 0o600]);
    }

    #[test]
    fn ca_rotation_replaces_the_ca_and_backs_up_the_previous_set() {
        let dir = fresh_dir("rotate-ca");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        let rotation = rotate_lan_in(&dir, "home.lan", true).unwrap();

        let backed_up = read_set(&rotation.backup);
        validate_certificates_in(&rotation.backup, "home.lan").unwrap();
        validate_certificates_in(&dir, "home.lan").unwrap();
        let curves = [curve(&dir.join("ca.pem")), curve(&dir.join("cert.pem"))];
        #[cfg(unix)]
        let modes = [
            mode(&rotation.backup),
            mode(&rotation.backup.join("ca-key.pem")),
            mode(&rotation.backup.join("key.pem")),
            mode(&dir.join("ca-key.pem")),
            mode(&dir.join("key.pem")),
        ];
        let staging_left = std::fs::read_dir(dir.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .any(|entry| {
                entry
                    .file_name()
                    .to_string_lossy()
                    .starts_with("self-host-tls-rotate-ca-")
                    && entry
                        .file_name()
                        .to_string_lossy()
                        .contains("rotation-staging")
            });
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&rotation.backup).unwrap();
        assert_eq!(backed_up, before);
        assert_ne!(rotation.old_ca_fingerprint, rotation.new_ca_fingerprint);
        assert_eq!(
            rotation.old_ca_fingerprint,
            ca_sha256_fingerprint_from_pem(&before[0]).unwrap()
        );
        assert_eq!(curves, [P384, P384]);
        assert!(!staging_left);
        #[cfg(unix)]
        assert_eq!(modes, [0o700, 0o600, 0o600, 0o600, 0o600]);
    }

    #[test]
    fn rotation_refuses_an_inconsistent_set_and_writes_nothing() {
        let dir = fresh_dir("rotate-broken");
        write_p256_set(&dir, "home.lan");
        std::fs::remove_file(dir.join("key.pem")).unwrap();
        let before: Vec<_> = ["ca.pem", "ca-key.pem", "cert.pem"]
            .map(|name| std::fs::read(dir.join(name)).unwrap())
            .into();

        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();

        let after: Vec<_> = ["ca.pem", "ca-key.pem", "cert.pem"]
            .map(|name| std::fs::read(dir.join(name)).unwrap())
            .into();
        let entries = std::fs::read_dir(&dir).unwrap().count();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(error.to_string().contains("found 3 of 4"), "{error}");
        assert_eq!(before, after);
        assert_eq!(entries, 3);
    }

    async fn handshake(dir: &Path, trusted_ca: &[u8]) -> Result<Vec<u8>, std::io::Error> {
        use std::sync::Arc;

        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let chain: Vec<_> =
            rustls_pemfile::certs(&mut std::fs::read(dir.join("cert.pem")).unwrap().as_slice())
                .collect::<Result<_, _>>()
                .unwrap();
        let key = rustls_pemfile::private_key(
            &mut std::fs::read(dir.join("key.pem")).unwrap().as_slice(),
        )
        .unwrap()
        .unwrap();
        let server = rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(chain, key)
            .unwrap();
        let mut roots = rustls::RootCertStore::empty();
        roots
            .add(pem::parse(trusted_ca).unwrap().into_contents().into())
            .unwrap();
        let client = rustls::ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let acceptor = tokio_rustls::TlsAcceptor::from(Arc::new(server));
        let served = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            acceptor.accept(stream).await.map(|_| ())
        });
        let stream = tokio::net::TcpStream::connect(address).await.unwrap();
        let connected = tokio_rustls::TlsConnector::from(Arc::new(client))
            .connect(
                rustls::pki_types::ServerName::try_from("app.home.lan").unwrap(),
                stream,
            )
            .await
            .map(|connection| connection.get_ref().1.peer_certificates().unwrap()[0].to_vec());
        let _ = served.await;
        connected
    }

    #[tokio::test]
    async fn a_reissued_p384_leaf_verifies_with_rustls_against_only_the_original_p256_ca() {
        let dir = fresh_dir("rustls-chain");
        let other = fresh_dir("rustls-other");
        write_p256_set(&dir, "home.lan");
        generate_certificates_in(&other, "home.lan").unwrap();
        let original_ca = std::fs::read(dir.join("ca.pem")).unwrap();

        let rotation = rotate_lan_in(&dir, "home.lan", false).unwrap();

        let leaf = certificate_der(&dir.join("cert.pem")).unwrap();
        let verified = handshake(&dir, &original_ca).await;
        let refused = handshake(&dir, &std::fs::read(other.join("ca.pem")).unwrap()).await;
        let curves = [curve(&dir.join("ca.pem")), curve(&dir.join("cert.pem"))];
        for path in [&dir, &other, &rotation.backup] {
            std::fs::remove_dir_all(path).unwrap();
        }
        assert_eq!(curves, [P256, P384]);
        assert_eq!(verified.unwrap(), leaf);
        assert!(refused.is_err(), "an unrelated CA must not verify the leaf");
    }

    #[cfg(unix)]
    #[test]
    fn symlinked_lan_files_are_refused_before_anything_changes() {
        use std::os::unix::fs::{PermissionsExt, symlink};

        let real = fresh_dir("symlink-real");
        let linked = fresh_dir("symlink-dir");
        write_p256_set(&real, "home.lan");
        std::fs::set_permissions(&real, std::fs::Permissions::from_mode(0o755)).unwrap();
        symlink(&real, &linked).unwrap();
        let through_dir = [
            validate_certificates_in(&linked, "home.lan").unwrap_err(),
            rotate_lan_in(&linked, "home.lan", false).unwrap_err(),
        ];
        let dir_mode = mode(&real);

        let files = fresh_dir("symlink-files");
        write_p256_set(&files, "home.lan");
        let before = read_set(&files);
        let outside = real.join("key.pem");
        std::fs::remove_file(files.join("key.pem")).unwrap();
        symlink(&outside, files.join("key.pem")).unwrap();
        std::fs::set_permissions(&outside, std::fs::Permissions::from_mode(0o644)).unwrap();
        let through_file = [
            validate_certificates_in(&files, "home.lan").unwrap_err(),
            rotate_lan_in(&files, "home.lan", true).unwrap_err(),
        ];
        let outside_mode = mode(&outside);
        let after = read_set(&files);
        let entries = std::fs::read_dir(files.parent().unwrap())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| {
                entry.file_name().to_string_lossy().starts_with(&format!(
                    "self-host-tls-symlink-files-{}.",
                    std::process::id()
                ))
            })
            .count();
        std::fs::remove_file(&linked).unwrap();
        std::fs::remove_dir_all(&real).unwrap();
        std::fs::remove_dir_all(&files).unwrap();
        for error in through_dir.iter().chain(&through_file) {
            assert!(error.to_string().contains("is a symlink"), "{error}");
        }
        assert_eq!(dir_mode, 0o755);
        assert_eq!(outside_mode, 0o644);
        assert_eq!(after[..3], before[..3]);
        assert_eq!(entries, 0, "no backup or staging directory was created");
    }

    fn fail_at(points: &[&'static str]) {
        FAILPOINTS.with(|failpoints| *failpoints.borrow_mut() = points.to_vec());
    }

    #[test]
    fn an_interrupted_swap_is_rolled_back_from_the_backup() {
        let dir = fresh_dir("rollback");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        fail_at(&["replace"]);
        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();
        fail_at(&[]);

        let after = read_set(&dir);
        let valid = validate_certificates_in(&dir, "home.lan");
        let marker = sibling(&dir, ROTATION_MARKER).unwrap().exists();
        let backup = rotation_backup(&dir, "home.lan").unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&backup).unwrap();
        assert!(error.to_string().contains("replace interrupted"), "{error}");
        assert_eq!(after, before);
        assert!(valid.is_ok(), "{valid:?}");
        assert!(!marker);
    }

    #[test]
    fn a_failed_rollback_keeps_the_marker_and_points_at_the_backup_not_at_reset() {
        let dir = fresh_dir("rollback-failed");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        fail_at(&["replace", "rollback"]);
        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();
        fail_at(&[]);

        let backup = rotation_backup(&dir, "home.lan").unwrap();
        let backed_up = read_set(&backup);
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        let marked = std::fs::read_to_string(&marker).unwrap();
        let invalid = validate_certificates_in(&dir, "home.lan").unwrap_err();
        std::fs::remove_file(&marker).unwrap();
        let newest = validate_certificates_in(&dir, "home.lan").unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&backup).unwrap();
        let error = error.to_string();
        assert!(error.contains("replace interrupted"), "{error}");
        assert!(error.contains("rollback interrupted"), "{error}");
        assert!(error.contains(&backup.display().to_string()), "{error}");
        assert_eq!(backed_up, before);
        assert_eq!(marked.trim_end(), backup.display().to_string());
        for invalid in [invalid, newest] {
            let invalid = invalid.to_string();
            assert!(invalid.contains(&backup.display().to_string()), "{invalid}");
            assert!(!invalid.contains("self-host reset"), "{invalid}");
        }
    }

    #[test]
    fn a_failed_marker_write_is_removed_with_the_staging_and_backup() {
        let dir = fresh_dir("marker-write");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        fail_at(&["marker"]);
        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();
        fail_at(&[]);

        let after = read_set(&dir);
        let left = rotation_entries("marker-write");
        let valid = validate_certificates_for_serve_in(&dir, "home.lan");
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(error.to_string().contains("marker interrupted"), "{error}");
        assert_eq!(after, before);
        assert_eq!(left, 0, "no marker, staging or backup remains");
        assert!(valid.is_ok(), "{valid:?}");
    }

    #[test]
    fn a_partial_marker_that_cannot_be_removed_keeps_its_backup() {
        let dir = fresh_dir("marker-stuck");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        fail_at(&["marker-sync", "unmark"]);
        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();
        fail_at(&[]);

        let after = read_set(&dir);
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        let marked = marker.exists();
        let backup = rotation_backup(&dir, "home.lan").unwrap();
        let backed_up = read_set(&backup);
        let backup_valid = validate_certificates_in(&backup, "home.lan");
        let left = rotation_entries("marker-stuck");
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_dir_all(&backup).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        let error = error.to_string();
        assert!(error.contains("marker-sync interrupted"), "{error}");
        assert!(error.contains("unmark interrupted"), "{error}");
        assert!(error.contains("were not changed"), "{error}");
        assert!(error.contains(&marker.display().to_string()), "{error}");
        assert!(error.contains(&backup.display().to_string()), "{error}");
        assert_eq!(after, before);
        assert!(marked);
        assert_eq!(backed_up, before);
        assert!(backup_valid.is_ok(), "{backup_valid:?}");
        assert_eq!(left, 2, "only the marker and the backup remain");
    }

    fn assert_names_backup_not_reset(error: &TlsError, backup: &Path) {
        let error = error.to_string();
        assert!(error.contains(&backup.display().to_string()), "{error}");
        assert!(!error.contains("self-host reset"), "{error}");
    }

    #[test]
    fn serving_refuses_an_interrupted_ca_swap_with_or_without_the_marker() {
        let dir = fresh_dir("serve-interrupted");
        write_p256_set(&dir, "home.lan");
        let before = read_set(&dir);

        fail_at(&["replace", "rollback"]);
        rotate_lan_in(&dir, "home.lan", true).unwrap_err();
        fail_at(&[]);

        let after = read_set(&dir);
        let backup = rotation_backup(&dir, "home.lan").unwrap();
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        let marked = validate_certificates_for_serve_in(&dir, "home.lan").unwrap_err();
        std::fs::remove_file(&marker).unwrap();
        let swapped = validate_certificates_for_serve_in(&dir, "home.lan").unwrap_err();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&backup).unwrap();
        assert_ne!(after[..2], before[..2]);
        assert_eq!(after[2..], before[2..]);
        assert!(marked.to_string().contains("did not finish"), "{marked}");
        assert!(
            marked.to_string().contains(&marker.display().to_string()),
            "{marked}"
        );
        assert!(swapped.to_string().contains("not signed by"), "{swapped}");
        for error in [&marked, &swapped] {
            assert_names_backup_not_reset(error, &backup);
        }
    }

    #[test]
    fn serving_refuses_a_mismatched_leaf_key_and_names_the_backup() {
        let dir = fresh_dir("serve-mismatch");
        let other = fresh_dir("serve-mismatch-other");
        write_p256_set(&dir, "home.lan");
        write_p256_set(&other, "home.lan");
        let rotation = rotate_lan_in(&dir, "home.lan", false).unwrap();
        std::fs::remove_file(dir.join("key.pem")).unwrap();
        std::fs::copy(other.join("key.pem"), dir.join("key.pem")).unwrap();

        let error = validate_certificates_for_serve_in(&dir, "home.lan").unwrap_err();

        for path in [&dir, &other, &rotation.backup] {
            std::fs::remove_dir_all(path).unwrap();
        }
        assert!(error.to_string().contains("does not match"), "{error}");
        assert_names_backup_not_reset(&error, &rotation.backup);
    }

    fn rotation_entries(name: &str) -> usize {
        let prefix = format!("self-host-tls-{name}-{}.", std::process::id());
        std::fs::read_dir(std::env::temp_dir())
            .unwrap()
            .filter_map(Result::ok)
            .filter(|entry| entry.file_name().to_string_lossy().starts_with(&prefix))
            .count()
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_rotation_marker_is_refused_without_touching_its_target() {
        let dir = fresh_dir("marker-symlink");
        let target = fresh_dir("marker-target");
        write_p256_set(&dir, "home.lan");
        std::fs::write(&target, "keep me\n").unwrap();
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        std::os::unix::fs::symlink(&target, &marker).unwrap();
        let before = read_set(&dir);

        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();

        let target_after = std::fs::read_to_string(&target).unwrap();
        let after = read_set(&dir);
        let entries = rotation_entries("marker-symlink");
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_file(&target).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(error.to_string().contains("is a symlink"), "{error}");
        assert_eq!(target_after, "keep me\n");
        assert_eq!(after, before);
        assert_eq!(
            entries, 1,
            "only the symlinked marker exists beside the set"
        );
    }

    #[test]
    fn an_existing_rotation_marker_is_kept_and_blocks_a_new_rotation() {
        let dir = fresh_dir("marker-existing");
        write_p256_set(&dir, "home.lan");
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        let recorded = copy_backup(&dir, 1);
        std::fs::write(&marker, format!("{}\n", recorded.display())).unwrap();
        let before = read_set(&dir);

        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();

        let marked = std::fs::read_to_string(&marker).unwrap();
        let after = read_set(&dir);
        let entries = rotation_entries("marker-existing");
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&recorded).unwrap();
        assert_eq!(marked, format!("{}\n", recorded.display()));
        assert_eq!(after, before);
        assert_eq!(entries, 2, "only the marker and its recorded backup remain");
        assert!(
            error.to_string().contains(&marker.display().to_string()),
            "{error}"
        );
        assert_names_backup_not_reset(&error, &recorded);
    }

    fn copy_backup(dir: &Path, stamp: i128) -> PathBuf {
        let backup = sibling(dir, &format!("{BACKUP_PREFIX}{stamp}")).unwrap();
        std::fs::create_dir(&backup).unwrap();
        copy_lan_files(dir, &backup).unwrap();
        backup
    }

    #[test]
    fn an_untrusted_marker_falls_back_to_the_newest_complete_backup() {
        let dir = fresh_dir("marker-untrusted");
        write_p256_set(&dir, "home.lan");
        let older = copy_backup(&dir, 1);
        let newest = copy_backup(&dir, 2);
        let incomplete = copy_backup(&dir, 3);
        std::fs::remove_file(incomplete.join("key.pem")).unwrap();
        let missing = sibling(&dir, &format!("{BACKUP_PREFIX}9")).unwrap();
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        let truncated = older.display().to_string();
        let truncated = &truncated[..truncated.len() - 1];

        let mut found = Vec::new();
        for recorded in [
            older.display().to_string(),
            format!("{truncated}\n"),
            format!("{}\n", missing.display()),
            format!("{}\n", incomplete.display()),
        ] {
            std::fs::write(&marker, recorded).unwrap();
            let refused = validate_certificates_for_serve_in(&dir, "home.lan").unwrap_err();
            found.push((rotation_backup(&dir, "home.lan"), refused.to_string()));
        }
        std::fs::write(&marker, format!("{}\n", older.display())).unwrap();
        let trusted = rotation_backup(&dir, "home.lan");

        std::fs::remove_file(&marker).unwrap();
        for path in [&dir, &older, &newest, &incomplete] {
            std::fs::remove_dir_all(path).unwrap();
        }
        assert_eq!(trusted.as_deref(), Some(older.as_path()));
        for (backup, refused) in found {
            assert_eq!(backup.as_deref(), Some(newest.as_path()));
            assert!(refused.contains(&newest.display().to_string()), "{refused}");
            assert!(
                !refused.contains(&format!("from {truncated} ")),
                "{refused}"
            );
            assert!(
                !refused.contains(&missing.display().to_string()),
                "{refused}"
            );
            assert!(
                !refused.contains(&incomplete.display().to_string()),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_newer_incomplete_backup_is_skipped_for_an_older_complete_one() {
        let dir = fresh_dir("backup-incomplete");
        write_p256_set(&dir, "home.lan");
        let complete = copy_backup(&dir, 1);
        let missing_key = copy_backup(&dir, 2);
        std::fs::remove_file(missing_key.join("key.pem")).unwrap();
        let corrupt = copy_backup(&dir, 3);
        std::fs::write(corrupt.join("cert.pem"), "truncated").unwrap();

        let backup = rotation_backup(&dir, "home.lan");

        for path in [&dir, &complete, &missing_key, &corrupt] {
            std::fs::remove_dir_all(path).unwrap();
        }
        assert_eq!(backup.as_deref(), Some(complete.as_path()));
    }

    #[test]
    fn a_marker_naming_the_live_or_a_foreign_set_falls_back_to_the_real_backup() {
        let dir = fresh_dir("marker-foreign");
        let foreign = fresh_dir("marker-foreign-other");
        write_p256_set(&dir, "home.lan");
        write_p256_set(&foreign, "home.lan");
        let backup = copy_backup(&dir, 1);
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();

        let mut found = Vec::new();
        for recorded in [&dir, &foreign] {
            std::fs::write(&marker, format!("{}\n", recorded.display())).unwrap();
            let refused = validate_certificates_for_serve_in(&dir, "home.lan").unwrap_err();
            found.push((rotation_backup(&dir, "home.lan"), refused.to_string()));
        }

        std::fs::remove_file(&marker).unwrap();
        for path in [&dir, &foreign, &backup] {
            std::fs::remove_dir_all(path).unwrap();
        }
        for (found, refused) in found {
            assert_eq!(found.as_deref(), Some(backup.as_path()));
            assert!(
                refused.contains(&format!("from {} into", backup.display())),
                "{refused}"
            );
            assert!(
                !refused.contains(&format!("from {} ", dir.display())),
                "{refused}"
            );
            assert!(
                !refused.contains(&foreign.display().to_string()),
                "{refused}"
            );
        }
    }

    #[test]
    fn a_corrupt_live_certificate_names_the_backup() {
        for name in ["ca.pem", "cert.pem"] {
            let label = format!("corrupt-{name}");
            let dir = fresh_dir(&label);
            write_p256_set(&dir, "home.lan");
            let backup = copy_backup(&dir, 1);
            std::fs::write(dir.join(name), "truncated").unwrap();

            let error = validate_certificates_for_serve_in(&dir, "home.lan").unwrap_err();

            std::fs::remove_dir_all(&dir).unwrap();
            std::fs::remove_dir_all(&backup).unwrap();
            assert!(error.to_string().contains("cannot parse"), "{error}");
            assert_names_backup_not_reset(&error, &backup);
        }
    }

    #[test]
    fn a_colliding_rotation_path_is_kept_and_the_attempt_leaves_nothing() {
        for suffix in [
            "rotation-backup-tmp-42",
            "before-rotation-42",
            "rotation-staging-42",
            "rotation-marker-42",
        ] {
            let name = format!("collide-{suffix}");
            let dir = fresh_dir(&name);
            write_p256_set(&dir, "home.lan");
            let before = read_set(&dir);
            let existing = sibling(&dir, suffix).unwrap();
            let sentinel = if suffix.starts_with("rotation-marker") {
                existing.clone()
            } else {
                std::fs::create_dir(&existing).unwrap();
                existing.join("keep")
            };
            std::fs::write(&sentinel, "keep").unwrap();

            let error = rotate_lan_with_stamp(&dir, "home.lan", true, 42).unwrap_err();

            let kept = std::fs::read_to_string(&sentinel);
            let after = read_set(&dir);
            let left = rotation_entries(&name);
            std::fs::remove_dir_all(&dir).unwrap();
            if existing.is_dir() {
                std::fs::remove_dir_all(&existing).unwrap();
            } else {
                std::fs::remove_file(&existing).unwrap();
            }
            assert!(
                error.to_string().contains(&existing.display().to_string()),
                "{suffix}: {error}"
            );
            assert_eq!(kept.unwrap(), "keep", "{suffix}");
            assert_eq!(after, before, "{suffix}");
            assert_eq!(left, 1, "{suffix}: only the colliding path remains");
        }
    }

    #[test]
    fn an_early_setup_failure_leaves_no_backup_or_staging() {
        for point in ["backup", "backup-sync", "staging-dir"] {
            let name = format!("early-{point}");
            let dir = fresh_dir(&name);
            write_p256_set(&dir, "home.lan");
            let before = read_set(&dir);

            fail_at(&[point]);
            let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();
            fail_at(&[]);

            let after = read_set(&dir);
            let left = rotation_entries(&name);
            let valid = validate_certificates_for_serve_in(&dir, "home.lan");
            std::fs::remove_dir_all(&dir).unwrap();
            assert!(
                error.to_string().contains(&format!("{point} interrupted")),
                "{error}"
            );
            assert_eq!(after, before, "{point}");
            assert_eq!(left, 0, "{point} left rotation entries behind");
            assert!(valid.is_ok(), "{point}: {valid:?}");
        }
    }

    #[test]
    fn a_marker_that_cannot_be_removed_reports_the_valid_new_set() {
        let dir = fresh_dir("marker-clear");
        write_p256_set(&dir, "home.lan");
        let old = ca_sha256_fingerprint_in(&dir).unwrap();

        fail_at(&["clear"]);
        let error = rotate_lan_in(&dir, "home.lan", true).unwrap_err();
        fail_at(&[]);

        let new = ca_sha256_fingerprint_in(&dir).unwrap();
        let valid = validate_certificates_in(&dir, "home.lan");
        let marker = sibling(&dir, ROTATION_MARKER).unwrap();
        let backup = rotation_backup(&dir, "home.lan").unwrap();
        std::fs::remove_file(&marker).unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        std::fs::remove_dir_all(&backup).unwrap();
        let error = error.to_string();
        assert!(valid.is_ok(), "{valid:?}");
        assert!(error.contains("are valid"), "{error}");
        for expected in [
            old,
            new,
            backup.display().to_string(),
            marker.display().to_string(),
        ] {
            assert!(error.contains(&expected), "{error}");
        }
    }

    #[test]
    fn certs_dir_is_under_platform_config() {
        let dir = certs_dir();
        assert!(dir.ends_with("certs"));
    }

    #[test]
    fn public_ca_fingerprint_is_computed_from_certificate_der() {
        let dir =
            std::env::temp_dir().join(format!("self-host-tls-public-ca-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        generate_certificates_in(&dir, "home.lan").unwrap();

        let ca = std::fs::read(dir.join("ca.pem")).unwrap();
        let fingerprint = ca_sha256_fingerprint_from_pem(&ca).unwrap();
        validate_public_ca(&ca).unwrap();

        let leaf = std::fs::read(dir.join("cert.pem")).unwrap();
        let error = validate_public_ca(&leaf).unwrap_err();

        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(fingerprint.len(), 95);
        assert!(error.to_string().contains("not a CA"));
    }
}
