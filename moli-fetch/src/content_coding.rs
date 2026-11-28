use url::Url;

/// Listed in Chromium's order. Like Chromium, advertise Brotli and Zstandard
/// only where intermediaries cannot see the body: over TLS or to localhost.
fn supported_content_codings(secure_or_local: bool) -> impl Iterator<Item = &'static str> {
    let version = curl::Version::get();
    [
        ("gzip", version.feature_libz()),
        ("deflate", version.feature_libz()),
        ("br", secure_or_local && version.feature_brotli()),
        ("zstd", secure_or_local && version.feature_zstd()),
    ]
    .into_iter()
    .filter_map(|(coding, supported)| supported.then_some(coding))
}

/// Choose the browser's header before cache lookup and transport setup so
/// negotiation and Vary matching use the same actual value.
pub(crate) fn default_accept_encoding(request_url: &Url) -> String {
    let secure_or_local = moli_url::is_potentially_trustworthy_url(request_url);
    let value = supported_content_codings(secure_or_local)
        .collect::<Vec<_>>()
        .join(", ");
    if value.is_empty() {
        "identity".to_owned()
    } else {
        value
    }
}
