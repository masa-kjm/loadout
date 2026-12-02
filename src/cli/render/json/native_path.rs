use std::path::Path;

#[cfg(unix)]
pub(super) fn encode(path: &Path) -> (&'static str, String) {
    use std::os::unix::ffi::OsStrExt;

    (
        "unix_bytes",
        hex(path.as_os_str().as_bytes().iter().copied()),
    )
}

#[cfg(windows)]
pub(super) fn encode(path: &Path) -> (&'static str, String) {
    use std::os::windows::ffi::OsStrExt;

    let bytes = path.as_os_str().encode_wide().flat_map(u16::to_le_bytes);
    ("windows_utf16le", hex(bytes))
}

fn hex(bytes: impl Iterator<Item = u8>) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    bytes
        .flat_map(|byte| {
            [
                char::from(DIGITS[usize::from(byte >> 4)]),
                char::from(DIGITS[usize::from(byte & 0xf)]),
            ]
        })
        .collect()
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use std::{
        ffi::OsString,
        os::windows::ffi::{OsStrExt, OsStringExt},
    };

    #[test]
    fn native_path_preserves_unpaired_utf16_surrogates() {
        let original = [0x0043, 0x003a, 0x005c, 0xd800, 0x0061, 0xdcff];
        let raw = OsString::from_wide(&original);
        let path = Path::new(&raw);
        assert!(path.to_str().is_none());

        let (encoding, hex) = encode(path);
        assert_eq!(encoding, "windows_utf16le");
        assert_eq!(hex, "43003a005c0000d86100ffdc");

        let units = (0..hex.len()).step_by(4).map(|index| {
            let low = u8::from_str_radix(&hex[index..index + 2], 16).unwrap();
            let high = u8::from_str_radix(&hex[index + 2..index + 4], 16).unwrap();
            u16::from_le_bytes([low, high])
        });
        let recovered = OsString::from_wide(&units.collect::<Vec<_>>());
        assert_eq!(recovered.encode_wide().collect::<Vec<_>>(), original);
    }
}
