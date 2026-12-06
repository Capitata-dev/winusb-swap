//! A throw-away signing key, a self-signed certificate, the catalog and its signature.
//!
//! The key lives only until the catalog is signed; dropping [`TempKey`] deletes it, so the certificate
//! can never sign anything else. The certificate is trusted only for the moment the package is staged.
//! Written from Microsoft's documentation of CryptoAPI, the catalog functions and SignerSignEx.

use std::path::Path;
use windows::Win32::Foundation::HANDLE;
use windows::Win32::Security::Cryptography::Catalog::{
    CRYPTCATMEMBER, CryptCATCDFClose, CryptCATCDFEnumMembersByCDFTagEx, CryptCATCDFOpen,
};
use windows::Win32::Security::Cryptography::*;
use windows::core::{HSTRING, PCWSTR, PSTR, PWSTR, w};

const PROV_RSA_AES: u32 = 24;
const CRYPT_NEWKEYSET: u32 = 0x8;
const CRYPT_DELETEKEYSET: u32 = 0x10;
const CRYPT_SILENT: u32 = 0x40;
const AT_SIGNATURE: u32 = 2;
const CERT_HASH_PROP_ID: u32 = 3;
/// DER of the extended key usage extension value: SEQUENCE { 1.3.6.1.5.5.7.3.3 (code signing) }.
const EKU_CODE_SIGNING: [u8; 12] = [
    0x30, 0x0A, 0x06, 0x08, 0x2B, 0x06, 0x01, 0x05, 0x05, 0x07, 0x03, 0x03,
];

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

/// A new RSA signing key in its own key container. Deleted on drop.
pub struct TempKey {
    prov: usize,
    container: Vec<u16>,
}

impl TempKey {
    pub fn new(name: &str) -> windows::core::Result<TempKey> {
        let container = wide(name);
        let mut prov = 0usize;
        unsafe {
            // A leftover container of the same name (from a crash) is removed first.
            let mut old = 0usize;
            let _ = CryptAcquireContextW(
                &mut old,
                PCWSTR(container.as_ptr()),
                w!("Microsoft Enhanced RSA and AES Cryptographic Provider"),
                PROV_RSA_AES,
                CRYPT_DELETEKEYSET | CRYPT_SILENT,
            );
            if old != 0 {
                let _ = CryptReleaseContext(old, 0);
            }
            CryptAcquireContextW(
                &mut prov,
                PCWSTR(container.as_ptr()),
                w!("Microsoft Enhanced RSA and AES Cryptographic Provider"),
                PROV_RSA_AES,
                CRYPT_NEWKEYSET | CRYPT_SILENT,
            )?;
            let mut key = 0usize;
            let r = CryptGenKey(
                prov,
                ALG_ID(AT_SIGNATURE),
                CRYPT_KEY_FLAGS(2048 << 16),
                &mut key,
            );
            if key != 0 {
                let _ = CryptDestroyKey(key);
            }
            let k = TempKey { prov, container };
            r?;
            Ok(k)
        }
    }

    /// A self-signed code signing certificate for this key.
    pub fn self_signed(&self, subject: &str) -> windows::core::Result<Cert> {
        unsafe {
            let x500 = HSTRING::from(subject);
            let mut len = 0u32;
            CertStrToNameW(
                X509_ASN_ENCODING,
                &x500,
                CERT_X500_NAME_STR,
                None,
                None,
                &mut len,
                None,
            )?;
            let mut name = vec![0u8; len as usize];
            CertStrToNameW(
                X509_ASN_ENCODING,
                &x500,
                CERT_X500_NAME_STR,
                None,
                Some(name.as_mut_ptr()),
                &mut len,
                None,
            )?;
            let blob = CRYPT_INTEGER_BLOB {
                cbData: len,
                pbData: name.as_mut_ptr(),
            };
            let mut prov_name = wide("Microsoft Enhanced RSA and AES Cryptographic Provider");
            let mut container = self.container.clone();
            let kpi = CRYPT_KEY_PROV_INFO {
                pwszContainerName: PWSTR(container.as_mut_ptr()),
                pwszProvName: PWSTR(prov_name.as_mut_ptr()),
                dwProvType: PROV_RSA_AES,
                dwFlags: CRYPT_KEY_FLAGS(0),
                cProvParam: 0,
                rgProvParam: std::ptr::null_mut(),
                dwKeySpec: AT_SIGNATURE,
            };
            let mut oid = *b"1.2.840.113549.1.1.11\0"; // sha256RSA
            let alg = CRYPT_ALGORITHM_IDENTIFIER {
                pszObjId: PSTR(oid.as_mut_ptr()),
                Parameters: CRYPT_INTEGER_BLOB::default(),
            };
            let mut eku_oid = *b"2.5.29.37\0";
            let mut eku = EKU_CODE_SIGNING;
            let mut ext = CERT_EXTENSION {
                pszObjId: PSTR(eku_oid.as_mut_ptr()),
                fCritical: false.into(),
                Value: CRYPT_INTEGER_BLOB {
                    cbData: eku.len() as u32,
                    pbData: eku.as_mut_ptr(),
                },
            };
            let exts = CERT_EXTENSIONS {
                cExtension: 1,
                rgExtension: &mut ext,
            };
            let ctx = CertCreateSelfSignCertificate(
                Some(HCRYPTPROV_OR_NCRYPT_KEY_HANDLE(self.prov)),
                &blob,
                CERT_CREATE_SELFSIGN_FLAGS(0),
                Some(&kpi),
                Some(&alg),
                None,
                None,
                Some(&exts),
            );
            if ctx.is_null() {
                return Err(windows::core::Error::from_thread());
            }
            Ok(Cert(ctx))
        }
    }
}

impl Drop for TempKey {
    fn drop(&mut self) {
        unsafe {
            let _ = CryptReleaseContext(self.prov, 0);
            // The key must not outlive the certificate's trust window: check
            // that the deletion worked, and say so if it did not.
            for _ in 0..2 {
                let mut gone = 0usize;
                let r = CryptAcquireContextW(
                    &mut gone,
                    PCWSTR(self.container.as_ptr()),
                    w!("Microsoft Enhanced RSA and AES Cryptographic Provider"),
                    PROV_RSA_AES,
                    CRYPT_DELETEKEYSET | CRYPT_SILENT,
                );
                if gone != 0 {
                    let _ = CryptReleaseContext(gone, 0);
                }
                if r.is_ok() {
                    return;
                }
            }
            eprintln!("winusb-swap: could not delete the temporary signing key");
        }
    }
}

pub struct Cert(*mut CERT_CONTEXT);

impl Cert {
    /// SHA-1 thumbprint in upper-case hex (the form certificate stores use).
    pub fn thumbprint(&self) -> windows::core::Result<String> {
        let mut buf = [0u8; 20];
        let mut len = buf.len() as u32;
        unsafe {
            CertGetCertificateContextProperty(
                self.0,
                CERT_HASH_PROP_ID,
                Some(buf.as_mut_ptr().cast()),
                &mut len,
            )?;
        }
        let len = (len as usize).min(buf.len());
        Ok(buf[..len].iter().map(|b| format!("{b:02X}")).collect())
    }

    /// Adds the certificate to LocalMachine `ROOT` and `TrustedPublisher`.
    pub fn trust(&self) -> windows::core::Result<()> {
        for store in ["ROOT", "TrustedPublisher"] {
            let s = open_machine_store(store)?;
            let r = unsafe {
                CertAddCertificateContextToStore(
                    Some(s),
                    self.0,
                    CERT_STORE_ADD_REPLACE_EXISTING,
                    None,
                )
            };
            unsafe {
                let _ = CertCloseStore(Some(s), 0);
            }
            r?;
        }
        Ok(())
    }
}

impl Drop for Cert {
    fn drop(&mut self) {
        unsafe {
            let _ = CertFreeCertificateContext(Some(self.0));
        }
    }
}

fn open_machine_store(name: &str) -> windows::core::Result<HCERTSTORE> {
    let n = wide(name);
    unsafe {
        CertOpenStore(
            CERT_STORE_PROV_SYSTEM_W,
            CERT_QUERY_ENCODING_TYPE(0),
            None,
            CERT_OPEN_STORE_FLAGS(CERT_SYSTEM_STORE_LOCAL_MACHINE),
            Some(n.as_ptr().cast()),
        )
    }
}

/// Removes the certificate with this thumbprint from LocalMachine `ROOT` and `TrustedPublisher`.
/// Returns how many copies were removed.
pub fn untrust(thumbprint: &str) -> windows::core::Result<u32> {
    let mut hash: Vec<u8> = (0..thumbprint.len() / 2)
        .filter_map(|i| u8::from_str_radix(&thumbprint[2 * i..2 * i + 2], 16).ok())
        .collect();
    if hash.len() != 20 {
        return Ok(0);
    }
    let blob = CRYPT_INTEGER_BLOB {
        cbData: hash.len() as u32,
        pbData: hash.as_mut_ptr(),
    };
    let mut removed = 0;
    for store in ["ROOT", "TrustedPublisher"] {
        let s = open_machine_store(store)?;
        loop {
            let c = unsafe {
                CertFindCertificateInStore(
                    s,
                    X509_ASN_ENCODING,
                    0,
                    CERT_FIND_SHA1_HASH,
                    Some((&blob as *const CRYPT_INTEGER_BLOB).cast()),
                    None,
                )
            };
            if c.is_null() {
                break;
            }
            // CertDeleteCertificateFromStore frees the context, even when it fails.
            if unsafe { CertDeleteCertificateFromStore(c) }.is_ok() {
                removed += 1;
            } else {
                break;
            }
        }
        unsafe {
            let _ = CertCloseStore(Some(s), 0);
        }
    }
    Ok(removed)
}

static CDF_FAILED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn cdf_error(area: u32, code: u32, line: PCWSTR) {
    CDF_FAILED.store(true, std::sync::atomic::Ordering::SeqCst);
    let l = unsafe { line.to_string() }.unwrap_or_default();
    eprintln!("winusb-swap: catalog definition error area={area:#x} code={code:#x} line={l}");
}

/// Builds the catalog described by a CDF file (what makecat does).
pub fn make_catalog(cdf: &Path) -> windows::core::Result<()> {
    CDF_FAILED.store(false, std::sync::atomic::Ordering::SeqCst);
    let p = HSTRING::from(cdf.as_os_str());
    unsafe {
        let h = CryptCATCDFOpen(&p, Some(cdf_error));
        if h.is_null() {
            return Err(windows::core::Error::from_thread());
        }
        let mut tag = PWSTR::null();
        let member: *const CRYPTCATMEMBER = std::ptr::null();
        loop {
            tag = CryptCATCDFEnumMembersByCDFTagEx(
                h,
                tag,
                Some(cdf_error),
                &member,
                true,
                std::ptr::null(),
            );
            if tag.is_null() {
                break;
            }
        }
        CryptCATCDFClose(h).ok()?;
    }
    if CDF_FAILED.load(std::sync::atomic::Ordering::SeqCst) {
        return Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::ERROR_INVALID_DATA.to_hresult(),
        ));
    }
    // The catalog must exist and be non-empty before anything signs it.
    let cat = cdf.with_extension("cat");
    match std::fs::metadata(&cat) {
        Ok(m) if m.len() > 0 => Ok(()),
        _ => Err(windows::core::Error::from_hresult(
            windows::Win32::Foundation::ERROR_INVALID_DATA.to_hresult(),
        )),
    }
}

/// Signs a file (here the catalog) with SHA-256 and the certificate's key.
pub fn sign_file(file: &Path, cert: &Cert) -> windows::core::Result<()> {
    let name = HSTRING::from(file.as_os_str());
    let mut file_info = SIGNER_FILE_INFO {
        cbSize: size_of::<SIGNER_FILE_INFO>() as u32,
        pwszFileName: PCWSTR(name.as_ptr()),
        hFile: HANDLE::default(),
    };
    let mut index = 0u32;
    let subject = SIGNER_SUBJECT_INFO {
        cbSize: size_of::<SIGNER_SUBJECT_INFO>() as u32,
        pdwIndex: &mut index,
        dwSubjectChoice: SIGNER_SUBJECT_FILE,
        Anonymous: SIGNER_SUBJECT_INFO_0 {
            pSignerFileInfo: &mut file_info,
        },
    };
    let mut store_info = SIGNER_CERT_STORE_INFO {
        cbSize: size_of::<SIGNER_CERT_STORE_INFO>() as u32,
        pSigningCert: cert.0,
        dwCertPolicy: SIGNER_CERT_POLICY_CHAIN,
        hCertStore: HCERTSTORE::default(),
    };
    let signer = SIGNER_CERT {
        cbSize: size_of::<SIGNER_CERT>() as u32,
        dwCertChoice: SIGNER_CERT_STORE,
        Anonymous: SIGNER_CERT_0 {
            pCertStoreInfo: &mut store_info,
        },
        hwnd: Default::default(),
    };
    let sig = SIGNER_SIGNATURE_INFO {
        cbSize: size_of::<SIGNER_SIGNATURE_INFO>() as u32,
        algidHash: CALG_SHA_256,
        dwAttrChoice: SIGNER_NO_ATTR,
        Anonymous: SIGNER_SIGNATURE_INFO_0 {
            pAttrAuthcode: std::ptr::null_mut(),
        },
        psAuthenticated: std::ptr::null_mut(),
        psUnauthenticated: std::ptr::null_mut(),
    };
    unsafe {
        let ctx = SignerSignEx(
            SIGNER_SIGN_FLAGS(0),
            &subject,
            &signer,
            &sig,
            None,
            PCWSTR::null(),
            None,
            None,
        )?;
        if !ctx.is_null() {
            let _ = SignerFreeSignerContext(ctx);
        }
    }
    Ok(())
}

/// Thumbprint of a certificate context, for sweep bookkeeping.
fn context_thumbprint(ctx: *mut CERT_CONTEXT) -> Option<String> {
    let mut buf = [0u8; 20];
    let mut len = buf.len() as u32;
    unsafe {
        CertGetCertificateContextProperty(
            ctx,
            CERT_HASH_PROP_ID,
            Some(buf.as_mut_ptr().cast()),
            &mut len,
        )
        .ok()?;
    }
    let len = (len as usize).min(buf.len());
    Some(buf[..len].iter().map(|b| format!("{b:02X}")).collect())
}

fn context_subject(ctx: *mut CERT_CONTEXT) -> Option<String> {
    let mut buf = vec![0u16; 512];
    let n =
        unsafe { CertGetNameStringW(ctx, CERT_NAME_SIMPLE_DISPLAY_TYPE, 0, None, Some(&mut buf)) };
    if n <= 1 {
        return None;
    }
    Some(String::from_utf16_lossy(&buf[..(n as usize - 1)]))
}

/// Removes leftover winusb-swap certificates from `ROOT` and
/// `TrustedPublisher`, except those whose thumbprint is in `keep` (a swap
/// may be staging with one right now). Returns how many were removed.
pub fn sweep_certs(keep: &std::collections::HashSet<String>) -> u32 {
    let mut removed = 0;
    for store in ["ROOT", "TrustedPublisher"] {
        let Ok(s) = open_machine_store(store) else {
            continue;
        };
        // Collect first: deleting while enumerating is not allowed.
        let mut doomed: Vec<*mut CERT_CONTEXT> = Vec::new();
        let mut prev: *mut CERT_CONTEXT = std::ptr::null_mut();
        loop {
            let ctx = unsafe { CertEnumCertificatesInStore(s, (!prev.is_null()).then_some(prev)) };
            if ctx.is_null() {
                break;
            }
            prev = ctx;
            let ours = context_subject(ctx).is_some_and(|sub| sub.starts_with("winusb-swap "));
            let kept = context_thumbprint(ctx).is_some_and(|t| keep.contains(&t));
            if ours && !kept {
                doomed.push(unsafe { CertDuplicateCertificateContext(Some(ctx)) });
            }
        }
        for ctx in doomed {
            if !ctx.is_null() && unsafe { CertDeleteCertificateFromStore(ctx) }.is_ok() {
                removed += 1;
            }
        }
        unsafe {
            let _ = CertCloseStore(Some(s), 0);
        }
    }
    removed
}

/// Names of this provider's key containers that winusb-swap created.
pub fn list_key_containers() -> Vec<String> {
    const PP_ENUMCONTAINERS: u32 = 2;
    const CRYPT_FIRST: u32 = 1;
    const CRYPT_NEXT: u32 = 2;
    let mut names = Vec::new();
    unsafe {
        let mut prov = 0usize;
        if CryptAcquireContextW(
            &mut prov,
            PCWSTR::null(),
            w!("Microsoft Enhanced RSA and AES Cryptographic Provider"),
            PROV_RSA_AES,
            CRYPT_SILENT,
        )
        .is_err()
        {
            return names;
        }
        let mut flags = CRYPT_FIRST;
        loop {
            let mut buf = [0u8; 512];
            let mut len = buf.len() as u32;
            if CryptGetProvParam(
                prov,
                PP_ENUMCONTAINERS,
                Some(buf.as_mut_ptr()),
                &mut len,
                flags,
            )
            .is_err()
            {
                break;
            }
            flags = CRYPT_NEXT;
            let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
            let name = String::from_utf8_lossy(&buf[..end]).into_owned();
            if name.starts_with("winusb-swap-") {
                names.push(name);
            }
        }
        let _ = CryptReleaseContext(prov, 0);
    }
    names
}

/// Deletes one key container by name.
pub fn delete_key_container(name: &str) -> bool {
    let container = wide(name);
    unsafe {
        let mut prov = 0usize;
        let r = CryptAcquireContextW(
            &mut prov,
            PCWSTR(container.as_ptr()),
            w!("Microsoft Enhanced RSA and AES Cryptographic Provider"),
            PROV_RSA_AES,
            CRYPT_DELETEKEYSET | CRYPT_SILENT,
        );
        if prov != 0 {
            let _ = CryptReleaseContext(prov, 0);
        }
        r.is_ok()
    }
}

/// True if `file` carries an embedded signature that Windows trusts
/// (revocation is not checked: the check must also work offline).
pub fn verify_signature(file: &Path) -> bool {
    use windows::Win32::Security::WinTrust::{
        WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
        WTD_REVOKE_NONE, WTD_STATEACTION_CLOSE, WTD_STATEACTION_VERIFY, WTD_UI_NONE,
        WinVerifyTrust,
    };
    let name = HSTRING::from(file.as_os_str());
    let mut file_info = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(name.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_NONE,
        dwUnionChoice: WTD_CHOICE_FILE,
        Anonymous: windows::Win32::Security::WinTrust::WINTRUST_DATA_0 {
            pFile: &mut file_info,
        },
        dwStateAction: WTD_STATEACTION_VERIFY,
        ..Default::default()
    };
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            windows::Win32::Foundation::HWND::default(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        )
    };
    data.dwStateAction = WTD_STATEACTION_CLOSE;
    unsafe {
        let _ = WinVerifyTrust(
            windows::Win32::Foundation::HWND::default(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast(),
        );
    }
    status == 0
}

/// The signer certificate's subject (simple display form) of a signed file,
/// or `None` if the file has no embedded signature.
pub fn signer_subject(file: &Path) -> Option<String> {
    let name = wide(&file.to_string_lossy());
    unsafe {
        let mut store = HCERTSTORE::default();
        let mut msg: *mut core::ffi::c_void = std::ptr::null_mut();
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            name.as_ptr().cast(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_TYPE_FLAGS(2), // CERT_QUERY_FORMAT_FLAG_BINARY
            0,
            None,
            None,
            None,
            Some(&mut store),
            Some(&mut msg),
            None,
        )
        .ok()?;
        let subject = (|| {
            let mut len = 0u32;
            CryptMsgGetParam(msg, CMSG_SIGNER_CERT_INFO_PARAM, 0, None, &mut len).ok()?;
            let mut buf = vec![0u8; len as usize];
            CryptMsgGetParam(
                msg,
                CMSG_SIGNER_CERT_INFO_PARAM,
                0,
                Some(buf.as_mut_ptr().cast()),
                &mut len,
            )
            .ok()?;
            let info = buf.as_ptr() as *const CERT_INFO;
            let ctx = CertFindCertificateInStore(
                store,
                X509_ASN_ENCODING,
                0,
                CERT_FIND_SUBJECT_CERT,
                Some(info.cast()),
                None,
            );
            if ctx.is_null() {
                return None;
            }
            let s = context_subject(ctx);
            let _ = CertFreeCertificateContext(Some(ctx));
            s
        })();
        if !msg.is_null() {
            let _ = CryptMsgClose(Some(msg));
        }
        let _ = CertCloseStore(Some(store), 0);
        subject
    }
}
