//! Lossless local paths for drag offers and file-menu invocations.

#[cfg(unix)]
use std::ffi::OsString;
#[cfg(unix)]
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

/// Maximum byte length of a selection's URI list.
pub const MAX_URI_LIST_BYTES: usize = 256 * 1024;

/// Maximum number of file paths in a selection.
pub const MAX_FILE_PATHS: usize = 4096;

/// Decode a `text/uri-list` offer into its ordered local paths.
///
/// Accepts LF or CRLF line endings, blank lines, and comment lines. Returns
/// `None` if any URI is invalid or non-local, the selection is empty, or a
/// selection limit is exceeded.
#[must_use]
pub fn decode_uri_list(bytes: &[u8]) -> Option<Vec<PathBuf>> {
    if bytes.len() > MAX_URI_LIST_BYTES {
        return None;
    }
    let mut paths = Vec::new();
    for line in bytes.split(|&byte| byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() || line[0] == b'#' {
            continue;
        }
        if paths.len() == MAX_FILE_PATHS {
            return None;
        }
        paths.push(decode_local_file_uri(line)?);
    }
    (!paths.is_empty()).then_some(paths)
}

/// Encode absolute native paths as ASCII, line-feed-separated local file URIs.
///
/// Returns `None` for an empty or oversized list, a relative path, or a path
/// containing a null byte. The last URI has no trailing newline.
#[must_use]
pub fn encode_uri_list(paths: &[PathBuf]) -> Option<Vec<u8>> {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    if paths.is_empty() || paths.len() > MAX_FILE_PATHS {
        return None;
    }
    let mut encoded = Vec::new();
    for (index, path) in paths.iter().enumerate() {
        #[cfg(unix)]
        let bytes = path.as_os_str().as_bytes();
        #[cfg(windows)]
        let native = path.to_str()?.replace('\\', "/");
        #[cfg(windows)]
        let bytes = {
            // The control protocol carries local drive paths only, never UNC devices.
            if !drive_path(native.as_bytes()) {
                return None;
            }
            native.as_bytes()
        };
        if !path.is_absolute() || bytes.contains(&0) || bytes.len() > MAX_URI_LIST_BYTES {
            return None;
        }
        if index != 0 {
            encoded.push(b'\n');
        }
        encoded.extend_from_slice(b"file://");
        #[cfg(windows)]
        encoded.push(b'/');
        for &byte in bytes {
            if is_unreserved(byte) || byte == b'/' {
                encoded.push(byte);
            } else {
                encoded.extend_from_slice(&[
                    b'%',
                    HEX[usize::from(byte >> 4)],
                    HEX[usize::from(byte & 0x0f)],
                ]);
            }
            if encoded.len() > MAX_URI_LIST_BYTES {
                return None;
            }
        }
    }
    Some(encoded)
}

/// Decode one local file URI, preserving all native path bytes.
///
/// Returns `None` for malformed or non-local URIs.
#[must_use]
pub fn decode_local_file_uri(uri: &[u8]) -> Option<PathBuf> {
    let (scheme, mut path) = uri.split_at_checked(5)?;
    if !scheme.eq_ignore_ascii_case(b"file:") {
        return None;
    }
    if let Some(authority_and_path) = path.strip_prefix(b"//") {
        let start = authority_and_path.iter().position(|&byte| byte == b'/')?;
        let (authority, local_path) = authority_and_path.split_at(start);
        if !authority.is_empty() && !authority.eq_ignore_ascii_case(b"localhost") {
            return None;
        }
        path = local_path;
    }
    if !path.starts_with(b"/") {
        return None;
    }

    let mut decoded = Vec::with_capacity(path.len());
    let mut bytes = path.iter().copied();
    while let Some(byte) = bytes.next() {
        let byte = match byte {
            b'%' => (hex_value(bytes.next()?)? << 4) | hex_value(bytes.next()?)?,
            b'/' | b'!' | b'$' | b'&' | b'\'' | b'(' | b')' | b'*' | b'+' | b',' | b';' | b'='
            | b':' | b'@' => byte,
            _ if is_unreserved(byte) => byte,
            _ => return None,
        };
        if byte == 0 {
            return None;
        }
        decoded.push(byte);
    }
    #[cfg(unix)]
    {
        Some(PathBuf::from(OsString::from_vec(decoded)))
    }
    #[cfg(windows)]
    {
        let drive = decoded.strip_prefix(b"/")?;
        if !drive_path(drive) {
            return None;
        }
        Some(PathBuf::from(
            std::str::from_utf8(drive).ok()?.replace('/', "\\"),
        ))
    }
}

#[cfg(windows)]
fn drive_path(path: &[u8]) -> bool {
    matches!(path, [b'A'..=b'Z' | b'a'..=b'z', b':', b'/', ..]) && !path[2..].contains(&b':')
}

fn is_unreserved(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~')
}

fn hex_value(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn local_drive_paths_round_trip() {
        let files = [
            PathBuf::from(r"C:\Users\Demo\Фото #1.png"),
            PathBuf::from(r"D:\Folder\100%.txt"),
        ];
        assert_eq!(
            decode_uri_list(&encode_uri_list(&files).unwrap()).unwrap(),
            files
        );
        assert_eq!(
            decode_local_file_uri(b"file:///C:/a%20file.txt"),
            Some(PathBuf::from(r"C:\a file.txt"))
        );
        assert!(decode_local_file_uri(b"file://server/share/path").is_none());
        assert!(decode_local_file_uri(b"file:////server/share/file").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn preserves_native_path_bytes_and_order() {
        let paths = [
            PathBuf::from("/tmp/one file.jpg"),
            PathBuf::from("/tmp/two?#.mp4"),
            PathBuf::from(OsString::from_vec(b"/tmp/%\r\n\xff".to_vec())),
        ];
        let encoded = encode_uri_list(&paths).unwrap();
        assert_eq!(
            encoded,
            b"file:///tmp/one%20file.jpg\nfile:///tmp/two%3F%23.mp4\nfile:///tmp/%25%0D%0A%FF"
        );
        assert_eq!(decode_uri_list(&encoded).unwrap(), paths);
        assert_eq!(
            decode_uri_list(b"# selection\r\n\r\nFILE://LOCALHOST/tmp/a+b\r\nfile:/tmp/%FF"),
            Some(vec![
                "/tmp/a+b".into(),
                OsString::from_vec(b"/tmp/\xff".to_vec()).into(),
            ])
        );
    }

    #[test]
    fn rejects_the_whole_selection_if_a_uri_is_invalid_or_remote() {
        for invalid in [
            "https://example.org/other",
            "file://remote/tmp/other",
            "file:relative",
            "file:///tmp/other?query",
            "file:///tmp/other#fragment",
            "file:///tmp/%0",
            "file:///tmp/%00",
            "file:///tmp/%1G",
            "file:///tmp/with space",
            "file:///tmp/é",
        ] {
            let offer = format!("file:///tmp/valid\r\n{invalid}\r\n");
            assert!(decode_uri_list(offer.as_bytes()).is_none(), "{invalid}");
        }
        assert!(decode_uri_list(b"# empty\r\n").is_none());
        assert!(encode_uri_list(&[PathBuf::from("relative")]).is_none());
    }

    #[test]
    fn bounds_the_encoded_size_and_file_count() {
        assert!(decode_uri_list(&vec![b'x'; MAX_URI_LIST_BYTES + 1]).is_none());
        assert!(decode_uri_list(&b"file:///tmp/file\n".repeat(MAX_FILE_PATHS + 1)).is_none());
        assert!(encode_uri_list(&vec!["/tmp/file".into(); MAX_FILE_PATHS + 1]).is_none());
        let path = PathBuf::from(format!("/{}", " ".repeat(MAX_URI_LIST_BYTES / 2)));
        assert!(encode_uri_list(&[path]).is_none());
    }
}
