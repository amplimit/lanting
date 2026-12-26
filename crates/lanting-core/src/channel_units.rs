//! The names the adapters of the chat apps the gateway runs go by (issue
//! #519): its template unit and instances, and where they are installed and
//! given what they run with. The gateway runs the instances; `lanting
//! channel` installs the binary and the template.

/// The kinds of chat app whose adapter the gateway can run.
pub const KINDS: [&str; 3] = ["telegram", "lark", "discord"];

/// Where the gateway keeps what it shares with the adapters it runs.
pub const RUNTIME_DIR: &str = "/run/lanting";

/// Below [`RUNTIME_DIR`]: what each instance is given, `<kind>/<account>.env`.
pub const ENV_DIR: &str = "channels";

/// Where an adapter's binary is installed: the template runs
/// `/usr/local/bin/%p`.
pub const BINARY_DIR: &str = "/usr/local/bin";

/// Where the template units are installed.
pub const TEMPLATE_DIR: &str = "/usr/local/lib/systemd/system";

/// The name of `kind`'s adapter: its binary's, its repository's under
/// amplimit, and its template's prefix.
#[must_use]
pub fn adapter_name(kind: &str) -> String {
    format!("lanting-channel-{kind}")
}

/// The unit the gateway runs the adapter of `kind`'s chat app `account` as.
#[must_use]
pub fn unit_name(kind: &str, account: &str) -> String {
    format!("lanting-channel-{kind}@{}.service", escape(account))
}

/// The template unit of `kind`'s adapters.
#[must_use]
pub fn template_name(kind: &str) -> String {
    format!("lanting-channel-{kind}@.service")
}

/// `text` as `systemd-escape` writes it: letters, digits, `:`, `_` and `.`
/// (but a leading `.`) are kept, `/` becomes `-`, and anything else
/// `\xNN`, byte by byte.
#[must_use]
pub fn escape(text: &str) -> String {
    use std::fmt::Write as _;
    let mut escaped = String::with_capacity(text.len());
    for (i, byte) in text.bytes().enumerate() {
        match byte {
            b'/' => escaped.push('-'),
            b'.' if i == 0 => {
                let _ = write!(escaped, "\\x{byte:02x}");
            }
            b if b.is_ascii_alphanumeric() || matches!(b, b':' | b'_' | b'.') => {
                escaped.push(char::from(b));
            }
            b => {
                let _ = write!(escaped, "\\x{b:02x}");
            }
        }
    }
    escaped
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_as_systemd_escapes_them() {
        assert_eq!(adapter_name("lark"), "lanting-channel-lark");
        assert_eq!(
            unit_name("lark", "eu-bot_2"),
            "lanting-channel-lark@eu\\x2dbot_2.service"
        );
        assert_eq!(escape("a/b.c:d"), "a-b.c:d");
        assert_eq!(escape(".x y"), "\\x2ex\\x20y");
        assert_eq!(template_name("discord"), "lanting-channel-discord@.service");
    }
}
