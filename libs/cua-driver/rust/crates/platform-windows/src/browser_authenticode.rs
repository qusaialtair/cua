// SPDX-License-Identifier: MIT
// Copyright (c) 2026 Cua AI, Inc.

//! Native Windows Authenticode evidence for isolated browser executables.
//!
//! PowerShell's `Get-AuthenticodeSignature` is an external, unbounded process
//! dependency and can stall before `browser_prepare` can even refuse or select
//! a browser. The checks here use the same operating-system trust and
//! certificate primitives directly: `WinVerifyTrust` establishes that the
//! embedded signature chains correctly, and the PKCS#7 signer certificate is
//! rendered as an X.500 subject for the caller's vendor-identity comparison.

use std::ffi::{OsStr, c_void};
use std::os::windows::ffi::OsStrExt as _;
use std::path::Path;

use windows::Win32::Foundation::HWND;
use windows::Win32::Security::Cryptography::{
    CERT_CONTEXT, CERT_INFO, CERT_NAME_STR_REVERSE_FLAG,
    CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED, CERT_QUERY_ENCODING_TYPE,
    CERT_QUERY_FORMAT_FLAG_BINARY, CERT_QUERY_OBJECT_FILE, CERT_STRING_TYPE, CERT_X500_NAME_STR,
    CMSG_SIGNER_INFO, CMSG_SIGNER_INFO_PARAM, CertCloseStore, CertFreeCertificateContext,
    CertGetSubjectCertificateFromStore, CertNameToStrW, CryptMsgClose, CryptMsgGetParam,
    CryptQueryObject, HCERTSTORE,
};
use windows::Win32::Security::WinTrust::{
    WINTRUST_ACTION_GENERIC_VERIFY_V2, WINTRUST_DATA, WINTRUST_FILE_INFO, WTD_CHOICE_FILE,
    WTD_REVOKE_WHOLECHAIN, WTD_STATEACTION_IGNORE, WTD_UI_NONE, WinVerifyTrust,
};
use windows::core::PCWSTR;

use crate::browser_installation_path::plain_windows_path;

/// Return the embedded signer certificate's X.500 subject after validating
/// the file's Authenticode chain. Revocation is checked across the chain; a
/// validation or extraction failure is an error rather than a missing signer.
pub(crate) fn authenticode_subject(path: &Path) -> Result<String, String> {
    let plain = path
        .to_str()
        .and_then(plain_windows_path)
        .ok_or_else(|| format!("{} has no plain Win32 path", path.display()))?;
    let wide = wide_nul(&plain);
    verify_file_trust(&wide)?;
    signer_subject(&wide)
}

fn wide_nul(value: &str) -> Vec<u16> {
    OsStr::new(value)
        .encode_wide()
        .chain(std::iter::once(0))
        .collect()
}

fn verify_file_trust(path: &[u16]) -> Result<(), String> {
    let mut file = WINTRUST_FILE_INFO {
        cbStruct: size_of::<WINTRUST_FILE_INFO>() as u32,
        pcwszFilePath: PCWSTR(path.as_ptr()),
        ..Default::default()
    };
    let mut data = WINTRUST_DATA {
        cbStruct: size_of::<WINTRUST_DATA>() as u32,
        dwUIChoice: WTD_UI_NONE,
        fdwRevocationChecks: WTD_REVOKE_WHOLECHAIN,
        dwUnionChoice: WTD_CHOICE_FILE,
        dwStateAction: WTD_STATEACTION_IGNORE,
        ..Default::default()
    };
    data.Anonymous.pFile = &mut file;
    let mut action = WINTRUST_ACTION_GENERIC_VERIFY_V2;
    let status = unsafe {
        WinVerifyTrust(
            HWND::default(),
            &mut action,
            (&mut data as *mut WINTRUST_DATA).cast::<c_void>(),
        )
    };
    if status == 0 {
        Ok(())
    } else {
        Err(format!(
            "WinVerifyTrust rejected the embedded signature: 0x{status:08x}"
        ))
    }
}

struct CertStoreGuard(HCERTSTORE);

impl Drop for CertStoreGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            let _ = unsafe { CertCloseStore(Some(self.0), 0) };
        }
    }
}

struct CryptMsgGuard(*mut c_void);

impl Drop for CryptMsgGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { CryptMsgClose(Some(self.0)) };
        }
    }
}

struct CertContextGuard(*const CERT_CONTEXT);

impl Drop for CertContextGuard {
    fn drop(&mut self) {
        if !self.0.is_null() {
            let _ = unsafe { CertFreeCertificateContext(Some(self.0)) };
        }
    }
}

fn signer_subject(path: &[u16]) -> Result<String, String> {
    let mut encoding = CERT_QUERY_ENCODING_TYPE::default();
    let mut store = HCERTSTORE::default();
    let mut message: *mut c_void = std::ptr::null_mut();
    unsafe {
        CryptQueryObject(
            CERT_QUERY_OBJECT_FILE,
            path.as_ptr().cast::<c_void>(),
            CERT_QUERY_CONTENT_FLAG_PKCS7_SIGNED_EMBED,
            CERT_QUERY_FORMAT_FLAG_BINARY,
            0,
            Some(&mut encoding),
            None,
            None,
            Some(&mut store),
            Some(&mut message),
            None,
        )
    }
    .map_err(|error| format!("could not open the embedded PKCS#7 signature: {error}"))?;
    let _store = CertStoreGuard(store);
    let _message = CryptMsgGuard(message);

    let mut signer_len = 0u32;
    unsafe { CryptMsgGetParam(message, CMSG_SIGNER_INFO_PARAM, 0, None, &mut signer_len) }
        .map_err(|error| format!("could not measure the embedded signer information: {error}"))?;
    if signer_len < size_of::<CMSG_SIGNER_INFO>() as u32 {
        return Err("the embedded signer information is truncated".to_owned());
    }

    // Vec<u64> gives the buffer pointer alignment suitable for the fixed
    // CMSG_SIGNER_INFO header even though the queried blob can carry trailing
    // authenticated-attribute data.
    let mut signer_buffer = vec![0u64; signer_len as usize / 8 + 1];
    unsafe {
        CryptMsgGetParam(
            message,
            CMSG_SIGNER_INFO_PARAM,
            0,
            Some(signer_buffer.as_mut_ptr().cast::<c_void>()),
            &mut signer_len,
        )
    }
    .map_err(|error| format!("could not read the embedded signer information: {error}"))?;
    let signer = unsafe { std::ptr::read(signer_buffer.as_ptr().cast::<CMSG_SIGNER_INFO>()) };

    let mut certificate_id = CERT_INFO::default();
    certificate_id.SerialNumber = signer.SerialNumber;
    certificate_id.Issuer = signer.Issuer;
    let certificate =
        unsafe { CertGetSubjectCertificateFromStore(store, encoding, &certificate_id) };
    if certificate.is_null() {
        return Err("the embedded signature does not contain its signer certificate".to_owned());
    }
    let certificate = CertContextGuard(certificate);
    certificate_subject(certificate.0, encoding)
}

fn certificate_subject(
    certificate: *const CERT_CONTEXT,
    encoding: CERT_QUERY_ENCODING_TYPE,
) -> Result<String, String> {
    let certificate_info = unsafe { (*certificate).pCertInfo };
    if certificate_info.is_null() {
        return Err("the signer certificate has no decoded certificate information".to_owned());
    }
    let subject = unsafe { &(*certificate_info).Subject };
    let kind = CERT_STRING_TYPE(CERT_X500_NAME_STR.0 | CERT_NAME_STR_REVERSE_FLAG);
    let needed = unsafe { CertNameToStrW(encoding, subject, kind, None) };
    if needed <= 1 {
        return Err("the signer certificate subject is empty".to_owned());
    }
    let mut buffer = vec![0u16; needed as usize];
    let written = unsafe { CertNameToStrW(encoding, subject, kind, Some(&mut buffer)) };
    if written <= 1 || written as usize > buffer.len() {
        return Err("could not render the signer certificate subject".to_owned());
    }
    String::from_utf16(&buffer[..written as usize - 1])
        .map_err(|error| format!("the signer certificate subject was not valid UTF-16: {error}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn installed_vendor_browsers_have_native_authenticode_subjects() {
        let candidates = [
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe",
        ];
        let outcomes = candidates
            .iter()
            .filter(|candidate| Path::new(candidate).is_file())
            .map(|candidate| (candidate, authenticode_subject(Path::new(candidate))))
            .collect::<Vec<_>>();
        assert!(
            outcomes.iter().any(|(_, subject)| subject.is_ok()),
            "at least one installed vendor browser must validate natively: {outcomes:?}"
        );
        for (_, subject) in outcomes
            .iter()
            .filter_map(|(path, subject)| subject.as_ref().ok().map(|subject| (path, subject)))
        {
            assert!(
                subject.contains("CN=") && subject.contains("O="),
                "subject must retain typed X.500 attributes: {subject}"
            );
        }
    }
}
