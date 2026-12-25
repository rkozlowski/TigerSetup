//! A `VS_VERSIONINFO` resource built in memory: the fixed `VS_FIXEDFILEINFO`
//! block, one `StringFileInfo` table for US English / Unicode (`040904b0`)
//! and the matching `VarFileInfo` translation — the same shape the resource
//! compiler emits for a `VERSIONINFO` statement, so `GetFileVersionInfo`
//! and Explorer read it the way they read any other executable's.
//!
//! The layout is a tree of nodes that each start `wLength, wValueLength,
//! wType, szKey`, pad to a 32-bit boundary before their value and again
//! before their children, and whose `wLength` counts the node without any
//! padding that follows it (the parent pads between children).

use windows_sys::Win32::Storage::FileSystem::{
    VFT_APP, VOS_NT_WINDOWS32, VS_FF_PRERELEASE, VS_FFI_SIGNATURE, VS_FFI_STRUCVERSION,
};

use tigersetup_format::version::ProductVersion;

/// The strings and versions a version resource carries. An empty string is
/// left out of the string table rather than written as an empty value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Identity {
    pub company_name: String,
    pub product_name: String,
    /// The product version as written.
    pub product_version: String,
    /// The same version parsed: the four numbers of the fixed block and of
    /// the `FileVersion` string, and whether it is a pre-release.
    pub version: ProductVersion,
    pub file_description: String,
    pub legal_copyright: String,
    pub original_filename: String,
    pub internal_name: String,
}

/// US English, Unicode: the language and code page of the one string table.
pub const LANGUAGE: u16 = 0x0409;
pub const CODE_PAGE: u16 = 1200;

/// The numeric version as Windows writes it: always four parts.
fn file_version(version: &ProductVersion) -> String {
    version
        .windows_parts()
        .map(|part| part.to_string())
        .join(".")
}

fn utf16z(text: &str) -> Vec<u16> {
    text.encode_utf16().chain(std::iter::once(0)).collect()
}

fn pad(out: &mut Vec<u8>) {
    while !out.len().is_multiple_of(4) {
        out.push(0);
    }
}

fn push_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn push_u32(out: &mut Vec<u8>, value: u32) {
    out.extend_from_slice(&value.to_le_bytes());
}

/// One node: header, key, padding, value (`is_text` decides `wType` and
/// whether `wValueLength` counts characters or bytes), padding, children.
fn node(key: &str, value: &[u8], is_text: bool, children: &[Vec<u8>]) -> Vec<u8> {
    let mut out = Vec::new();
    push_u16(&mut out, 0); // wLength, patched below
    let value_length = if is_text {
        (value.len() / 2) as u16
    } else {
        value.len() as u16
    };
    push_u16(&mut out, value_length);
    push_u16(&mut out, if is_text { 1 } else { 0 });
    for unit in utf16z(key) {
        push_u16(&mut out, unit);
    }
    if !value.is_empty() {
        pad(&mut out);
        out.extend_from_slice(value);
    }
    for child in children {
        pad(&mut out);
        out.extend_from_slice(child);
    }
    let length = out.len() as u16;
    out[0..2].copy_from_slice(&length.to_le_bytes());
    out
}

fn string_node(name: &str, value: &str) -> Vec<u8> {
    let mut bytes = Vec::new();
    for unit in utf16z(value) {
        push_u16(&mut bytes, unit);
    }
    node(name, &bytes, true, &[])
}

fn fixed_file_info(identity: &Identity) -> Vec<u8> {
    let [major, minor, patch, revision] = identity.version.windows_parts().map(u32::from);
    let (ms, ls) = ((major << 16) | minor, (patch << 16) | revision);
    let flags = if identity.version.is_pre_release() {
        VS_FF_PRERELEASE
    } else {
        0
    };
    let mut out = Vec::with_capacity(52);
    push_u32(&mut out, VS_FFI_SIGNATURE as u32);
    push_u32(&mut out, VS_FFI_STRUCVERSION as u32);
    // The file version, then the product version.
    for _ in 0..2 {
        push_u32(&mut out, ms);
        push_u32(&mut out, ls);
    }
    push_u32(&mut out, 0x3f); // dwFileFlagsMask
    push_u32(&mut out, flags); // dwFileFlags
    push_u32(&mut out, VOS_NT_WINDOWS32);
    push_u32(&mut out, VFT_APP as u32);
    push_u32(&mut out, 0); // dwFileSubtype
    push_u32(&mut out, 0); // dwFileDateMS
    push_u32(&mut out, 0); // dwFileDateLS
    out
}

/// The complete `VS_VERSIONINFO` resource for an identity.
pub fn encode(identity: &Identity) -> Vec<u8> {
    let file_version = file_version(&identity.version);
    let strings: Vec<Vec<u8>> = [
        ("CompanyName", &identity.company_name),
        ("FileDescription", &identity.file_description),
        ("FileVersion", &file_version),
        ("InternalName", &identity.internal_name),
        ("LegalCopyright", &identity.legal_copyright),
        ("OriginalFilename", &identity.original_filename),
        ("ProductName", &identity.product_name),
        ("ProductVersion", &identity.product_version),
    ]
    .into_iter()
    .filter(|(_, value)| !value.is_empty())
    .map(|(name, value)| string_node(name, value))
    .collect();
    let table = node(
        &format!("{LANGUAGE:04x}{CODE_PAGE:04x}"),
        &[],
        true,
        &strings,
    );
    let string_file_info = node("StringFileInfo", &[], true, &[table]);

    let mut translation = Vec::with_capacity(4);
    push_u16(&mut translation, LANGUAGE);
    push_u16(&mut translation, CODE_PAGE);
    let var = node("Translation", &translation, false, &[]);
    let var_file_info = node("VarFileInfo", &[], true, &[var]);

    node(
        "VS_VERSION_INFO",
        &fixed_file_info(identity),
        false,
        &[string_file_info, var_file_info],
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_blob_is_dword_aligned_and_starts_with_the_fixed_block() {
        let identity = Identity {
            company_name: "IT Tiger".into(),
            product_name: "Sample".into(),
            product_version: "1.2.3".into(),
            version: ProductVersion::parse("1.2.3").unwrap(),
            file_description: "Sample Setup".into(),
            legal_copyright: String::new(),
            original_filename: String::new(),
            internal_name: String::new(),
        };
        let blob = encode(&identity);
        assert_eq!(u16::from_le_bytes([blob[0], blob[1]]) as usize, blob.len());
        assert_eq!(u16::from_le_bytes([blob[2], blob[3]]), 52);
        assert_eq!(u16::from_le_bytes([blob[4], blob[5]]), 0);
        // "VS_VERSION_INFO\0" is 16 characters: the fixed block follows the
        // 6-byte header, the 32-byte key and 2 bytes of padding.
        let fixed = 6 + 32 + 2;
        assert_eq!(
            u32::from_le_bytes(blob[fixed..fixed + 4].try_into().unwrap()),
            0xFEEF04BD
        );
        let file_ms = u32::from_le_bytes(blob[fixed + 8..fixed + 12].try_into().unwrap());
        assert_eq!(file_ms, (1 << 16) | 2);
        let flags = |blob: &[u8]| blob[fixed + 28];
        assert_eq!(flags(&blob), 0);
        let pre_release = Identity {
            product_version: "1.2.3-rc.1".into(),
            version: ProductVersion::parse("1.2.3-rc.1").unwrap(),
            ..identity.clone()
        };
        assert_eq!(flags(&encode(&pre_release)), VS_FF_PRERELEASE as u8);
        // The same identity encodes to the same bytes.
        assert_eq!(blob, encode(&identity));
        // An omitted string shrinks the blob rather than writing an empty value.
        let with_copyright = Identity {
            legal_copyright: "(c) IT Tiger".into(),
            ..identity
        };
        assert!(encode(&with_copyright).len() > blob.len());
    }
}
