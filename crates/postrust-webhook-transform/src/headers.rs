//! What both plugins have to know of a header's name.

/// Whether a header says how the body is framed, which only the client that
/// sends it knows.
pub fn is_framing(name: &str) -> bool {
    matches!(name, "content-length" | "transfer-encoding" | "connection")
}

/// A name as every server would read it. Many servers (anything speaking CGI
/// or WSGI) hand their application `x_key` and `x-key` under one name, so two
/// names are the same where this is.
pub fn plain(name: &str) -> String {
    name.to_ascii_lowercase().replace('_', "-")
}
