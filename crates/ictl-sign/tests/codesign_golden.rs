//! Golden byte-for-byte equivalence and determinism tests for `vendor/apple-codesign`
//! through the exact signing and Mach-O inspection paths used by `ictl-sign` and `plume_core`.
//!
//! No private key material is stored in the repository: a test-only RSA-2048 key is derived
//! deterministically at runtime from [`TEST_KEY_SEED`] using [`TestSha256Drbg`], and only the
//! matching public X.509 certificate DER (`testdata/test_cert.der`) is committed.
//!
//! To regenerate golden fixtures from an untouched baseline (never run during normal CI):
//! `ICTL_UPDATE_CODESIGN_GOLDEN=1 cargo test -p ictl-sign --test codesign_golden`

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use apple_codesign::{
    AppleCertificate, CodeSigningSlot, KnownCertificate, MachFile, UniversalBinaryBuilder,
    cryptography::{InMemoryPrivateKey, PrivateKey},
};
use chrono::{DateTime, Utc};
use plume_core::{SettingsScope, SigningSettings, UnifiedSigner};
use rsa::pkcs1::EncodeRsaPrivateKey;
use rsa::pkcs8::EncodePrivateKey;
use rsa::rand_core::{Infallible, TryCryptoRng, TryRng};
use sha2::{Digest, Sha256};
use x509_certificate::{CapturedX509Certificate, Sign as _};

/// Public non-secret label used to seed the deterministic test-only RSA-2048 DRBG.
const TEST_KEY_SEED: &[u8] = b"iphone-control/pr4c-golden-test-key/v1/not-a-secret";
/// Fixed UTC signing timestamp (`2026-12-06T10:00:00Z`) embedded via `SigningSettings::set_signing_time`.
const SIGNING_TIME_UNIX: i64 = 1_796_551_200;
/// Synthetic Apple Developer Team ID (never a real team ID or device UDID).
const TEAM_ID: &str = "TEAM0000AA";
/// Synthetic entitlements XML applied to the main `.app` bundle (matches WDA iOS entitlements shape).
const APP_ENTITLEMENTS_XML: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>application-identifier</key>
	<string>TEAM0000AA.com.example.WebDriverAgentRunner.xctrunner</string>
	<key>get-task-allow</key>
	<true/>
	<key>keychain-access-groups</key>
	<array>
		<string>TEAM0000AA.*</string>
	</array>
</dict>
</plist>
"#;

/// Deterministic SHA-256 counter DRBG (`SHA-256(seed || counter_le_u64)`) for test-only RSA-2048
/// key derivation so the repository never needs to store a private key file.
struct TestSha256Drbg {
    seed: &'static [u8],
    counter: u64,
    buf: [u8; 32],
    pos: usize,
}

impl TestSha256Drbg {
    fn new(seed: &'static [u8]) -> Self {
        Self { seed, counter: 0, buf: [0u8; 32], pos: 32 }
    }

    fn refill(&mut self) {
        let mut h = Sha256::new();
        h.update(self.seed);
        h.update(self.counter.to_le_bytes());
        self.buf.copy_from_slice(&h.finalize());
        self.counter += 1;
        self.pos = 0;
    }
}

impl TryRng for TestSha256Drbg {
    type Error = Infallible;

    fn try_next_u32(&mut self) -> Result<u32, Infallible> {
        let mut b = [0u8; 4];
        self.try_fill_bytes(&mut b)?;
        Ok(u32::from_le_bytes(b))
    }

    fn try_next_u64(&mut self) -> Result<u64, Infallible> {
        let mut b = [0u8; 8];
        self.try_fill_bytes(&mut b)?;
        Ok(u64::from_le_bytes(b))
    }

    fn try_fill_bytes(&mut self, dst: &mut [u8]) -> Result<(), Infallible> {
        let mut off = 0;
        while off < dst.len() {
            if self.pos == self.buf.len() {
                self.refill();
            }
            let take = (dst.len() - off).min(self.buf.len() - self.pos);
            dst[off..off + take].copy_from_slice(&self.buf[self.pos..self.pos + take]);
            self.pos += take;
            off += take;
        }
        Ok(())
    }
}

impl TryCryptoRng for TestSha256Drbg {}

struct TempDir(tempfile::TempDir);

impl TempDir {
    fn new(label: &str) -> Self {
        let dir = tempfile::Builder::new().prefix(&format!("ictl-sign-golden-{label}-")).tempdir().unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        self.0.path()
    }
}

fn testdata_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata")
}

fn sha256_hex(bytes: &[u8]) -> String {
    let digest = Sha256::digest(bytes);
    let mut s = String::with_capacity(64);
    for b in digest {
        use std::fmt::Write as _;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn derive_test_rsa_key() -> rsa::PrivateKey {
    let mut rng = TestSha256Drbg::new(TEST_KEY_SEED);
    rsa::PrivateKey::new(&mut rng, 2048).expect("deterministic RSA-2048 derivation must succeed")
}

fn load_or_create_test_cert(rsa_key: &rsa::PrivateKey) -> CapturedX509Certificate {
    let cert_path = testdata_dir().join("test_cert.der");
    let pkcs8 = rsa_key.to_pkcs8_der().unwrap();
    let pair = x509_certificate::InMemorySigningKeyPair::from_pkcs8_der(pkcs8.as_bytes()).unwrap();

    if std::env::var_os("ICTL_UPDATE_CODESIGN_GOLDEN").is_some() && !cert_path.exists() {
        std::fs::create_dir_all(testdata_dir()).unwrap();
        let mut builder = x509_certificate::X509CertificateBuilder::default();
        builder.subject().append_common_name_utf8_string("Apple Development: Test Fixture (TEAM0000AA)").unwrap();
        builder.subject().append_organizational_unit_utf8_string(TEAM_ID).unwrap();
        builder.subject().append_organization_utf8_string("Test Organization").unwrap();
        builder.subject().append_country_utf8_string("US").unwrap();
        builder.validity_duration(chrono::Duration::days(3650));
        let cert = builder.create_with_key_pair(&pair).unwrap();
        std::fs::write(&cert_path, cert.encode_der().unwrap()).unwrap();
        return cert;
    }

    let der = std::fs::read(&cert_path)
        .unwrap_or_else(|e| panic!("missing committed public test certificate {}: {e}", cert_path.display()));
    let cert = CapturedX509Certificate::from_der(der).expect("test_cert.der must be valid X.509 DER");
    assert_eq!(
        cert.public_key_data().as_ref(),
        pair.public_key_data().as_ref(),
        "test_cert.der public key must match deterministic TestSha256Drbg RSA-2048 key"
    );
    cert
}

/// Build a minimal valid 64-bit Mach-O binary (`arm64` or `x86_64`, `MH_EXECUTE` or `MH_DYLIB`)
/// with `__TEXT` (leaving header padding for `LC_CODE_SIGNATURE`), final `__LINKEDIT` segment,
/// and `LC_BUILD_VERSION` targeting iOS 17.0.0 so `apple-codesign` exercises the full iOS signing
/// path (including DER entitlements).
fn build_synthetic_macho(cputype: u32, cpusubtype: u32, is_dylib: bool, code_word: u32) -> Vec<u8> {
    const MH_MAGIC_64: u32 = 0xFEED_FACF;
    const MH_EXECUTE: u32 = 2;
    const MH_DYLIB: u32 = 6;
    const MH_FLAGS: u32 = 0x0020_0085; // MH_NOUNDEFS | MH_DYLDLINK | MH_TWOLEVEL | MH_PIE
    const LC_SEGMENT_64: u32 = 0x19;
    const LC_ID_DYLIB: u32 = 0x0D;
    const LC_BUILD_VERSION: u32 = 0x32;
    const PLATFORM_IOS: u32 = 2;
    const IOS_17_0_0: u32 = 17 << 16;
    const S_ATTR_PURE_INSTRUCTIONS: u32 = 0x8000_0400; // PURE_INSTRUCTIONS | SOME_INSTRUCTIONS

    let text_page_size: u64 = if cputype == 0x0100_000C { 0x4000 } else { 0x1000 };
    let linkedit_fileoff = text_page_size;
    let linkedit_filesize: u64 = 0x100;
    let total_len = (linkedit_fileoff + linkedit_filesize) as usize;
    let text_vmaddr: u64 = if is_dylib { 0 } else { 0x1_0000_0000 };

    let mut cmds = Vec::<u8>::new();
    let mut ncmds: u32 = 0;

    let push_seg64 = |out: &mut Vec<u8>,
                      name: &str,
                      vmaddr: u64,
                      vmsize: u64,
                      fileoff: u64,
                      filesize: u64,
                      maxprot: u32,
                      initprot: u32,
                      nsects: u32,
                      extra_len: u32| {
        let cmdsize = 72 + extra_len;
        out.extend_from_slice(&LC_SEGMENT_64.to_le_bytes());
        out.extend_from_slice(&cmdsize.to_le_bytes());
        let mut segname = [0u8; 16];
        segname[..name.len()].copy_from_slice(name.as_bytes());
        out.extend_from_slice(&segname);
        out.extend_from_slice(&vmaddr.to_le_bytes());
        out.extend_from_slice(&vmsize.to_le_bytes());
        out.extend_from_slice(&fileoff.to_le_bytes());
        out.extend_from_slice(&filesize.to_le_bytes());
        out.extend_from_slice(&maxprot.to_le_bytes());
        out.extend_from_slice(&initprot.to_le_bytes());
        out.extend_from_slice(&nsects.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes()); // flags
    };

    if !is_dylib {
        push_seg64(&mut cmds, "__PAGEZERO", 0, 0x1_0000_0000, 0, 0, 0, 0, 0, 0);
        ncmds += 1;
    }

    // __TEXT segment with one __text section starting at file offset 0x0800 (well past load commands).
    let sect_off: u32 = 0x0800;
    let sect_size: u64 = 16;
    push_seg64(&mut cmds, "__TEXT", text_vmaddr, text_page_size, 0, text_page_size, 5, 5, 1, 80);
    let mut sectname = [0u8; 16];
    sectname[..6].copy_from_slice(b"__text");
    let mut segname = [0u8; 16];
    segname[..6].copy_from_slice(b"__TEXT");
    cmds.extend_from_slice(&sectname);
    cmds.extend_from_slice(&segname);
    cmds.extend_from_slice(&(text_vmaddr + u64::from(sect_off)).to_le_bytes());
    cmds.extend_from_slice(&sect_size.to_le_bytes());
    cmds.extend_from_slice(&sect_off.to_le_bytes());
    cmds.extend_from_slice(&2u32.to_le_bytes()); // align 2^2 = 4
    cmds.extend_from_slice(&0u32.to_le_bytes()); // reloff
    cmds.extend_from_slice(&0u32.to_le_bytes()); // nreloc
    cmds.extend_from_slice(&S_ATTR_PURE_INSTRUCTIONS.to_le_bytes());
    cmds.extend_from_slice(&0u32.to_le_bytes()); // reserved1
    cmds.extend_from_slice(&0u32.to_le_bytes()); // reserved2
    cmds.extend_from_slice(&0u32.to_le_bytes()); // reserved3
    ncmds += 1;

    // __LINKEDIT must be the last segment.
    push_seg64(
        &mut cmds,
        "__LINKEDIT",
        text_vmaddr + text_page_size,
        text_page_size,
        linkedit_fileoff,
        linkedit_filesize,
        1,
        1,
        0,
        0,
    );
    ncmds += 1;

    if is_dylib {
        // LC_ID_DYLIB: header (24 bytes) + null-terminated path padded to 8-byte alignment.
        let path = b"@rpath/WebDriverAgentLib.framework/WebDriverAgentLib\0";
        let padded = (24 + path.len()).div_ceil(8) * 8;
        cmds.extend_from_slice(&LC_ID_DYLIB.to_le_bytes());
        cmds.extend_from_slice(&(padded as u32).to_le_bytes());
        cmds.extend_from_slice(&24u32.to_le_bytes()); // name offset
        cmds.extend_from_slice(&2u32.to_le_bytes()); // timestamp
        cmds.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // current_version 1.0.0
        cmds.extend_from_slice(&0x0001_0000u32.to_le_bytes()); // compatibility_version 1.0.0
        cmds.extend_from_slice(path);
        cmds.resize(cmds.len() + (padded - 24 - path.len()), 0);
        ncmds += 1;
    }

    // LC_BUILD_VERSION (24 bytes): iOS 17.0.0, SDK 17.0.0, 0 tools.
    cmds.extend_from_slice(&LC_BUILD_VERSION.to_le_bytes());
    cmds.extend_from_slice(&24u32.to_le_bytes());
    cmds.extend_from_slice(&PLATFORM_IOS.to_le_bytes());
    cmds.extend_from_slice(&IOS_17_0_0.to_le_bytes());
    cmds.extend_from_slice(&IOS_17_0_0.to_le_bytes());
    cmds.extend_from_slice(&0u32.to_le_bytes());
    ncmds += 1;

    let mut out = vec![0u8; total_len];
    let mut hdr = Vec::with_capacity(32);
    hdr.extend_from_slice(&MH_MAGIC_64.to_le_bytes());
    hdr.extend_from_slice(&cputype.to_le_bytes());
    hdr.extend_from_slice(&cpusubtype.to_le_bytes());
    hdr.extend_from_slice(&(if is_dylib { MH_DYLIB } else { MH_EXECUTE }).to_le_bytes());
    hdr.extend_from_slice(&ncmds.to_le_bytes());
    hdr.extend_from_slice(&(cmds.len() as u32).to_le_bytes());
    hdr.extend_from_slice(&MH_FLAGS.to_le_bytes());
    hdr.extend_from_slice(&0u32.to_le_bytes()); // reserved

    out[..32].copy_from_slice(&hdr);
    out[32..32 + cmds.len()].copy_from_slice(&cmds);

    // Fill 16 bytes of deterministic instructions at __text.
    let base = sect_off as usize;
    for i in 0..4 {
        out[base + i * 4..base + (i + 1) * 4].copy_from_slice(&code_word.to_le_bytes());
    }
    // Fill deterministic sentinel bytes in __LINKEDIT.
    for (i, b) in out[linkedit_fileoff as usize..].iter_mut().enumerate() {
        *b = (i as u8).wrapping_mul(17).wrapping_add(3);
    }
    out
}

const CPU_TYPE_ARM64: u32 = 0x0100_000C;
const CPU_TYPE_X86_64: u32 = 0x0100_0007;

fn make_signing_settings<'a>(key: &'a dyn PrivateKey, cert: &CapturedX509Certificate) -> SigningSettings<'a> {
    let mut settings = SigningSettings::default();
    settings.set_signing_key(key.as_key_info_signer(), cert.clone());
    settings.chain_apple_certificates();
    settings.set_team_id_from_signing_certificate();
    settings.set_team_id(TEAM_ID);
    settings.set_signing_time(DateTime::<Utc>::from_timestamp(SIGNING_TIME_UNIX, 0).unwrap());
    settings.set_for_notarization(false);
    settings.set_shallow(true);
    settings
}

#[derive(Debug, PartialEq, Eq)]
struct SignedSlots {
    code_directory: Vec<u8>,
    entitlements: Option<Vec<u8>>,
    entitlements_der: Option<Vec<u8>>,
    requirements: Vec<u8>,
    cms_signature: Vec<u8>,
    code_resources: Vec<u8>,
    signed_macho: Vec<u8>,
}

fn extract_signed_bundle_artifacts(bundle_dir: &Path, exe_name: &str) -> SignedSlots {
    let signed_macho = std::fs::read(bundle_dir.join(exe_name)).unwrap();
    let code_resources = std::fs::read(bundle_dir.join("_CodeSignature/CodeResources")).unwrap();
    let mach = MachFile::parse(&signed_macho).expect("signed Mach-O must parse");
    let macho = mach.nth_macho(0).expect("single-arch Mach-O must have slice 0");
    let sig = macho.code_signature().expect("code_signature parse").expect("must contain embedded signature");

    let slot_bytes = |slot: CodeSigningSlot| -> Option<Vec<u8>> { sig.find_slot(slot).map(|e| e.data.to_vec()) };
    SignedSlots {
        code_directory: slot_bytes(CodeSigningSlot::CodeDirectory).expect("CodeDirectory slot"),
        entitlements: slot_bytes(CodeSigningSlot::Entitlements),
        entitlements_der: slot_bytes(CodeSigningSlot::EntitlementsDer),
        requirements: slot_bytes(CodeSigningSlot::RequirementSet).expect("RequirementSet slot"),
        cms_signature: slot_bytes(CodeSigningSlot::Signature).expect("Signature slot"),
        code_resources,
        signed_macho,
    }
}

#[derive(Debug, PartialEq, Eq)]
struct FullRunOutput {
    app: SignedSlots,
    xctest: SignedSlots,
    framework: SignedSlots,
    standalone_macho: Vec<u8>,
    fat_macho: Vec<u8>,
}

fn write_info_plist(dir: &Path, bundle_id: &str, executable: &str) {
    let mut d = plist::Dictionary::new();
    d.insert("CFBundleIdentifier".into(), bundle_id.into());
    d.insert("CFBundleExecutable".into(), executable.into());
    d.insert("CFBundleInfoDictionaryVersion".into(), "6.0".into());
    d.insert("CFBundlePackageType".into(), "APPL".into());
    plist::Value::Dictionary(d).to_file_xml(dir.join("Info.plist")).unwrap();
}

fn run_full_signing_pipeline(key: &dyn PrivateKey, cert: &CapturedX509Certificate, label: &str) -> FullRunOutput {
    let tmp = TempDir::new(label);
    let app_dir = tmp.path().join("Payload/WebDriverAgentRunner-Runner.app");
    let xctest_dir = app_dir.join("PlugIns/WebDriverAgentRunner.xctest");
    let fw_dir = xctest_dir.join("Frameworks/WebDriverAgentLib.framework");
    for d in [&app_dir, &xctest_dir, &fw_dir, &app_dir.join("en.lproj")] {
        std::fs::create_dir_all(d).unwrap();
    }

    write_info_plist(&app_dir, "com.example.WebDriverAgentRunner.xctrunner", "WebDriverAgentRunner-Runner");
    write_info_plist(&xctest_dir, "com.example.WebDriverAgentRunner", "WebDriverAgentRunner");
    write_info_plist(&fw_dir, "com.example.WebDriverAgentLib", "WebDriverAgentLib");
    std::fs::write(app_dir.join("en.lproj/InfoPlist.strings"), b"\"CFBundleDisplayName\" = \"WDA\";\n").unwrap();

    let app_exe = build_synthetic_macho(CPU_TYPE_ARM64, 0, false, 0xD65F_03C0);
    let xctest_exe = build_synthetic_macho(CPU_TYPE_ARM64, 0, true, 0xD503_201F);
    let fw_dylib = build_synthetic_macho(CPU_TYPE_ARM64, 0, true, 0xD65F_03C0);
    std::fs::write(app_dir.join("WebDriverAgentRunner-Runner"), &app_exe).unwrap();
    std::fs::write(xctest_dir.join("WebDriverAgentRunner"), &xctest_exe).unwrap();
    std::fs::write(fw_dir.join("WebDriverAgentLib"), &fw_dylib).unwrap();

    // Sign in exact ictl-sign depth-first order: Framework -> XCTest (no entitlements) -> App (with entitlements).
    let bundles = ictl_sign::bundle::collect_sorted(&app_dir).unwrap();
    assert_eq!(bundles.len(), 3);
    for b in bundles.iter().filter(|b| b.kind.should_be_signed()) {
        let mut settings = make_signing_settings(key, cert);
        if b.kind.has_entitlements() {
            settings.set_entitlements_xml(SettingsScope::Main, APP_ENTITLEMENTS_XML).unwrap();
        }
        UnifiedSigner::new(settings).sign_path_in_place(&b.dir).unwrap();
    }
    key.finish().unwrap();

    let app = extract_signed_bundle_artifacts(&app_dir, "WebDriverAgentRunner-Runner");
    let xctest = extract_signed_bundle_artifacts(&xctest_dir, "WebDriverAgentRunner");
    let framework = extract_signed_bundle_artifacts(&fw_dir, "WebDriverAgentLib");

    // Standalone Mach-O signing path (exercises UnifiedSigner::sign_macho + 0o755 patch).
    let standalone_path = tmp.path().join("standalone-helper");
    std::fs::write(&standalone_path, &app_exe).unwrap();
    let mut standalone_settings = make_signing_settings(key, cert);
    standalone_settings.set_binary_identifier(SettingsScope::Main, "com.example.standalone-helper");
    UnifiedSigner::new(standalone_settings).sign_path_in_place(&standalone_path).unwrap();
    let standalone_macho = std::fs::read(&standalone_path).unwrap();

    // UniversalBinaryBuilder path (matches vendor/plume_core/src/utils/macho.rs).
    let x86_slice = build_synthetic_macho(CPU_TYPE_X86_64, 3, false, 0x9090_90C3);
    let mut fat_builder = UniversalBinaryBuilder::default();
    fat_builder.add_binary(&app.signed_macho).unwrap();
    fat_builder.add_binary(&x86_slice).unwrap();
    let mut fat_macho = Vec::new();
    fat_builder.write(&mut fat_macho).unwrap();

    FullRunOutput { app, xctest, framework, standalone_macho, fat_macho }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
struct ArtifactDigest {
    len: usize,
    sha256: String,
}

fn digest_of(bytes: &[u8]) -> ArtifactDigest {
    ArtifactDigest { len: bytes.len(), sha256: sha256_hex(bytes) }
}

/// Core equivalence + double-run determinism test:
/// 1. Signs the 3-tier WDA bundle, standalone Mach-O, and Fat Mach-O twice from scratch and proves
///    100% byte-for-byte determinism across runs (and across PKCS#8 vs PKCS#1 key import).
/// 2. Verifies every critical signature slot and `CodeResources` file byte-for-byte against
///    committed golden fixtures captured from untouched `main` (`b9a7ae9`), plus exact SHA-256 and
///    lengths for every full signed Mach-O and Fat Mach-O binary.
#[test]
fn codesign_bundle_macho_and_universal_outputs_match_golden_byte_for_byte() {
    let rsa_key = derive_test_rsa_key();
    let cert = load_or_create_test_cert(&rsa_key);

    let pkcs8_der = rsa_key.to_pkcs8_der().unwrap();
    let pkcs1_der = rsa_key.to_pkcs1_der().unwrap();
    let key_pkcs8 = InMemoryPrivateKey::from_pkcs8_der(pkcs8_der.as_bytes()).expect("from_pkcs8_der");
    let key_pkcs1 = InMemoryPrivateKey::from_pkcs1_der(pkcs1_der.as_bytes()).expect("from_pkcs1_der");

    let run1 = run_full_signing_pipeline(&key_pkcs8, &cert, "run1");
    let run2 = run_full_signing_pipeline(&key_pkcs1, &cert, "run2");
    assert_eq!(run1, run2, "signing must be 100% byte-for-byte deterministic across runs and PKCS#8/PKCS#1");

    // Verify expected slot presence/absence across .app, .xctest, and .framework.
    let app_ent = run1.app.entitlements.as_ref().expect(".app must have Entitlements XML slot");
    let app_ent_der = run1.app.entitlements_der.as_ref().expect(".app must have EntitlementsDer slot (plist_der/rasn)");
    assert!(run1.xctest.entitlements.is_none(), ".xctest must be signed without Entitlements XML");
    assert!(run1.xctest.entitlements_der.is_none(), ".xctest must be signed without EntitlementsDer");
    assert!(run1.framework.entitlements.is_none(), ".framework must be signed without Entitlements XML");
    assert!(run1.framework.entitlements_der.is_none(), ".framework must be signed without EntitlementsDer");

    // Verify plume_core's MachFile / EmbeddedSignature read path on both single-arch and Fat Mach-O.
    let parsed_app = MachFile::parse(&run1.app.signed_macho).unwrap();
    let app_macho = parsed_app.nth_macho(0).unwrap();
    let app_sig = app_macho.code_signature().unwrap().unwrap();
    let parsed_ent_xml = app_sig.entitlements().unwrap().expect("EmbeddedSignature::entitlements()");
    assert!(parsed_ent_xml.as_str().contains("get-task-allow"), "entitlements must retain get-task-allow");
    assert!(app_sig.entitlements_der().unwrap().is_some(), "EmbeddedSignature::entitlements_der() must parse");

    let parsed_fat = MachFile::parse(&run1.fat_macho).unwrap();
    let fat_slices: Vec<_> = parsed_fat.iter_macho().collect();
    assert_eq!(fat_slices.len(), 2, "Fat Mach-O must contain both arm64 and x86_64 slices");
    assert_eq!(fat_slices[0].data, run1.app.signed_macho.as_slice());
    assert!(fat_slices[0].code_signature().unwrap().is_some());

    let raw_files: [(&str, &[u8]); 10] = [
        ("app_code_directory.bin", &run1.app.code_directory),
        ("app_entitlements.xml", app_ent),
        ("app_entitlements.der", app_ent_der),
        ("app_requirements.bin", &run1.app.requirements),
        ("app_cms.der", &run1.app.cms_signature),
        ("app_code_resources.xml", &run1.app.code_resources),
        ("xctest_code_directory.bin", &run1.xctest.code_directory),
        ("xctest_code_resources.xml", &run1.xctest.code_resources),
        ("framework_code_directory.bin", &run1.framework.code_directory),
        ("framework_code_resources.xml", &run1.framework.code_resources),
    ];

    let mut manifest = BTreeMap::<String, ArtifactDigest>::new();
    for (name, bytes) in &raw_files {
        manifest.insert((*name).to_string(), digest_of(bytes));
    }
    manifest.insert("app_signed_macho".into(), digest_of(&run1.app.signed_macho));
    manifest.insert("xctest_signed_macho".into(), digest_of(&run1.xctest.signed_macho));
    manifest.insert("framework_signed_macho".into(), digest_of(&run1.framework.signed_macho));
    manifest.insert("standalone_signed_macho".into(), digest_of(&run1.standalone_macho));
    manifest.insert("fat_universal_macho".into(), digest_of(&run1.fat_macho));

    let dir = testdata_dir();
    let manifest_path = dir.join("golden_manifest.json");
    if std::env::var_os("ICTL_UPDATE_CODESIGN_GOLDEN").is_some() {
        std::fs::create_dir_all(&dir).unwrap();
        for (name, bytes) in &raw_files {
            std::fs::write(dir.join(name), bytes).unwrap();
        }
        let mut json = serde_json::to_string_pretty(&manifest).unwrap();
        json.push('\n');
        std::fs::write(&manifest_path, json).unwrap();
        return;
    }

    for (name, actual) in &raw_files {
        let expected = std::fs::read(dir.join(name))
            .unwrap_or_else(|e| panic!("missing golden file {}: {e}", dir.join(name).display()));
        assert_eq!(
            *actual,
            expected.as_slice(),
            "golden mismatch for {name}: expected sha256={} (len {}), got sha256={} (len {})",
            sha256_hex(&expected),
            expected.len(),
            sha256_hex(actual),
            actual.len(),
        );
    }

    let expected_manifest: BTreeMap<String, ArtifactDigest> = serde_json::from_slice(
        &std::fs::read(&manifest_path)
            .unwrap_or_else(|e| panic!("missing golden manifest {}: {e}", manifest_path.display())),
    )
    .expect("golden_manifest.json must parse");
    assert_eq!(manifest, expected_manifest, "golden_manifest.json SHA-256 / length mismatch");
}

/// Guards Impactor's `0o755` executable permission patch in `vendor/apple-codesign/src/signing.rs`
/// on standalone Mach-O signing alongside exact golden bytes.
#[test]
fn codesign_standalone_macho_sets_0o755_permissions_and_matches_golden() {
    let rsa_key = derive_test_rsa_key();
    let cert = load_or_create_test_cert(&rsa_key);
    let pkcs8_der = rsa_key.to_pkcs8_der().unwrap();
    let key = InMemoryPrivateKey::from_pkcs8_der(pkcs8_der.as_bytes()).unwrap();

    let tmp = TempDir::new("chmod755");
    let path = tmp.path().join("standalone-helper");
    let raw = build_synthetic_macho(CPU_TYPE_ARM64, 0, false, 0xD65F_03C0);
    std::fs::write(&path, &raw).unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    }

    let mut settings = make_signing_settings(&key, &cert);
    settings.set_binary_identifier(SettingsScope::Main, "com.example.standalone-helper");
    UnifiedSigner::new(settings).sign_path_in_place(&path).unwrap();
    key.finish().unwrap();

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o755, "Impactor 0o755 patch must mark signed Mach-O executable");
    }

    if std::env::var_os("ICTL_UPDATE_CODESIGN_GOLDEN").is_none() {
        let signed = std::fs::read(&path).unwrap();
        let manifest: BTreeMap<String, ArtifactDigest> =
            serde_json::from_slice(&std::fs::read(testdata_dir().join("golden_manifest.json")).unwrap()).unwrap();
        assert_eq!(
            digest_of(&signed),
            manifest["standalone_signed_macho"],
            "standalone signed Mach-O must match golden digest"
        );
    }
}

/// Verifies all embedded Apple CA certificates (`apple_certificates.rs`) remain intact and that
/// `SigningSettings::chain_apple_certificates()` + `set_team_id_from_signing_certificate()` keep
/// working identically.
#[test]
fn codesign_apple_certificate_chain_and_team_id_extraction_work() {
    assert_eq!(KnownCertificate::all().len(), 24, "all 24 embedded Apple certificates must be present");

    let rsa_key = derive_test_rsa_key();
    let pkcs8_der = rsa_key.to_pkcs8_der().unwrap();
    let key = InMemoryPrivateKey::from_pkcs8_der(pkcs8_der.as_bytes()).unwrap();

    // 1. An Apple-signed intermediate (WWDR G3) must chain up to Apple Root CA and report OU "G3".
    let wwdr_g3 = (*KnownCertificate::WwdrG3).clone();
    assert!(wwdr_g3.chains_to_apple_root_ca());
    let mut apple_settings = SigningSettings::default();
    apple_settings.set_signing_key(key.as_key_info_signer(), wwdr_g3);
    let chained = apple_settings.chain_apple_certificates().expect("WWDR G3 must chain to Apple Root CA");
    assert_eq!(chained.len(), 1);
    assert_eq!(chained[0], *KnownCertificate::AppleRootCa);
    assert_eq!(apple_settings.certificate_chain().len(), 1);
    assert_eq!(apple_settings.set_team_id_from_signing_certificate(), Some("G3"));

    // 2. A non-Apple self-signed test cert must not falsely chain or extract an Apple team ID.
    let self_signed = load_or_create_test_cert(&rsa_key);
    let mut local_settings = SigningSettings::default();
    local_settings.set_signing_key(key.as_key_info_signer(), self_signed);
    assert!(local_settings.chain_apple_certificates().is_none());
    assert!(local_settings.set_team_id_from_signing_certificate().is_none());
}

/// Regression guard (PR-4C / D25): ensures `apple-codesign` stays trimmed (`default-features = false`)
/// so pruned vulnerable and unused transitive crates (`spake2`/old `curve25519-dalek`, `crypto-bigint 0.5.5`
/// via `p256`/`elliptic-curve`, `apple-xar`, `unsafe-libyaml`, etc.) cannot silently creep back into
/// the workspace `Cargo.lock`.
#[test]
fn codesign_cargo_lock_excludes_pruned_vulnerable_dependencies() {
    let lock_path = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.lock");
    let raw =
        std::fs::read_to_string(&lock_path).unwrap_or_else(|e| panic!("failed to read {}: {e}", lock_path.display()));

    let mut packages: Vec<(String, String)> = Vec::new();
    let mut cur_name: Option<String> = None;
    let mut cur_version: Option<String> = None;
    let flush = |pkgs: &mut Vec<(String, String)>, name: &mut Option<String>, ver: &mut Option<String>| {
        if let (Some(n), Some(v)) = (name.take(), ver.take()) {
            pkgs.push((n, v));
        }
    };

    for line in raw.lines() {
        let trimmed = line.trim();
        if trimmed == "[[package]]" {
            flush(&mut packages, &mut cur_name, &mut cur_version);
        } else if let Some(rest) = trimmed.strip_prefix("name = ") {
            cur_name = Some(rest.trim_matches('"').to_string());
        } else if let Some(rest) = trimmed.strip_prefix("version = ") {
            cur_version = Some(rest.trim_matches('"').to_string());
        }
    }
    flush(&mut packages, &mut cur_name, &mut cur_version);

    assert!(packages.len() > 100, "unexpectedly small Cargo.lock ({} packages)", packages.len());

    const FORBIDDEN_CRATES: &[&str] = &[
        "spake2",
        "p256",
        "elliptic-curve",
        "apple-xar",
        "apple-flat-package",
        "serde_yaml",
        "unsafe-libyaml",
        "p12",
        "dialoguer",
        "figment",
        "xml-rs",
        "bzip2-sys",
        "lzma-sys",
    ];
    for forbidden in FORBIDDEN_CRATES {
        let found: Vec<&str> = packages.iter().filter(|(n, _)| n == forbidden).map(|(_, v)| v.as_str()).collect();
        assert!(
            found.is_empty(),
            "pruned crate `{forbidden}` re-entered Cargo.lock with version(s) {found:?}; \
             check `apple-codesign` features in vendor/plume_core/Cargo.toml and vendor/apple-codesign/Cargo.toml"
        );
    }

    // RemotePairing needs this reviewed version for Ed25519/X25519. Earlier releases are
    // affected by RUSTSEC-2026-0620. Keep spake2 forbidden above (D25).
    for (_, version) in packages.iter().filter(|(name, _)| name == "curve25519-dalek") {
        assert_eq!(version, "5.1.0", "unapproved curve25519-dalek in Cargo.lock");
    }

    let legacy_crypto_bigint: Vec<&str> = packages
        .iter()
        .filter(|(n, v)| n == "crypto-bigint" && (v.starts_with("0.5.") || v.starts_with("0.6.")))
        .map(|(_, v)| v.as_str())
        .collect();
    assert!(
        legacy_crypto_bigint.is_empty(),
        "vulnerable legacy `crypto-bigint` version(s) {legacy_crypto_bigint:?} re-entered Cargo.lock"
    );
}

/// Regression guard (PR-4C / D25): when the `ecdsa` feature of `apple-codesign` is disabled,
/// `InMemoryPrivateKey::from_pkcs8_der` must reject a valid P-256 PKCS#8 private key with an
/// explicit `Err` rather than panicking or silently misparsing.
#[test]
fn codesign_disabled_ecdsa_rejects_p256_pkcs8_with_error_without_panicking() {
    // Build a syntactically valid RFC 5958 / RFC 5915 P-256 PKCS#8 PrivateKeyInfo DER
    // with trivial scalar d = 1 (programmatic, no secret material).
    let mut der = Vec::with_capacity(67);
    der.extend_from_slice(&[
        0x30, 0x41, // SEQUENCE (65 bytes)
        0x02, 0x01, 0x00, // INTEGER 0 (v1)
        0x30, 0x13, // SEQUENCE AlgorithmIdentifier (19 bytes)
        0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, // OID 1.2.840.10045.2.1 (id-ecPublicKey)
        0x06, 0x08, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, // OID 1.2.840.10045.3.1.7 (prime256v1)
        0x04, 0x27, // OCTET STRING (39 bytes)
        0x30, 0x25, // SEQUENCE ECPrivateKey (37 bytes)
        0x02, 0x01, 0x01, // INTEGER 1 (ecPrivkeyVer1)
        0x04, 0x20, // OCTET STRING privateKey (32 bytes)
    ]);
    der.resize(der.len() + 31, 0x00);
    der.push(0x01);
    assert_eq!(der.len(), 67);

    let err = InMemoryPrivateKey::from_pkcs8_der(&der)
        .expect_err("P-256 PKCS#8 key must be rejected cleanly when apple-codesign `ecdsa` feature is off");
    let msg = err.to_string();
    assert!(
        msg.contains("ECDSA") && msg.contains("ecdsa"),
        "expected explicit disabled-ecdsa error message, got: {msg}"
    );
}
