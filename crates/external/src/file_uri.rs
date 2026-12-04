use std::path::PathBuf;

pub fn is_file_uri(uri: &str) -> bool {
    uri.split_once("://")
        .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("file"))
}

pub fn local_file_uri_path(uri: &str) -> Option<PathBuf> {
    file_uri_path(uri, |_| false)
}

pub(crate) fn working_directory_uri_path(uri: &str) -> Option<PathBuf> {
    file_uri_path(uri, |host| {
        let mut hostname = [0; 256];
        if unsafe { libc::gethostname(hostname.as_mut_ptr().cast(), hostname.len()) } != 0 {
            return false;
        }
        std::ffi::CStr::from_bytes_until_nul(&hostname)
            .is_ok_and(|name| name.to_bytes().eq_ignore_ascii_case(host.as_bytes()))
    })
}

fn file_uri_path(uri: &str, is_local_host: impl FnOnce(&str) -> bool) -> Option<PathBuf> {
    let (scheme, rest) = uri.split_once("://")?;
    let (host, path) = rest.split_at(rest.find('/')?);
    if !scheme.eq_ignore_ascii_case("file")
        || !(host.is_empty() || host.eq_ignore_ascii_case("localhost") || is_local_host(host))
    {
        return None;
    }
    let path = percent_encoding::percent_decode_str(path)
        .decode_utf8()
        .ok()?;
    (!path.contains('\0')).then(|| PathBuf::from(path.as_ref()))
}
