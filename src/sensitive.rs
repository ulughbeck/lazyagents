use crate::config::STATE_DIR;
use std::path::{Component, Path};

/// Directories whose files hold credentials or runtime state.
const SENSITIVE_DIRS: [&str; 9] = [
    STATE_DIR,
    ".lazyagents",
    ".git",
    ".ssh",
    ".aws",
    ".gnupg",
    ".azure",
    ".kube",
    ".docker",
];
const SENSITIVE_NAMES: [&str; 12] = [
    ".netrc",
    ".npmrc",
    ".pypirc",
    ".credentials.json",
    "credentials",
    "credentials.json",
    "auth.json",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
    ".htpasswd",
];
const SENSITIVE_EXTENSIONS: [&str; 6] = ["pem", "key", "p12", "pfx", "jks", "keystore"];
/// Suffixes of `.env` files that hold no secrets.
const ENV_SAMPLES: [&str; 4] = [".example", ".sample", ".template", ".dist"];

/// Whether the path names a credential file or a file in a credential or state directory.
pub(crate) fn sensitive(path: &Path) -> bool {
    let lower = |part: &std::ffi::OsStr| part.to_string_lossy().to_lowercase();
    let in_directory = path.parent().is_some_and(|parent| {
        parent.components().any(|part| match part {
            Component::Normal(part) => SENSITIVE_DIRS.contains(&lower(part).as_str()),
            _ => false,
        })
    });
    let name = path.file_name().map(lower).unwrap_or_default();
    let env = name.strip_prefix(".env").is_some_and(|rest| {
        rest.is_empty() || (rest.starts_with('.') && !ENV_SAMPLES.contains(&rest))
    });
    let extension = path.extension().map(lower).unwrap_or_default();
    let stem = path.file_stem().map(lower).unwrap_or_default();
    in_directory
        || env
        || SENSITIVE_NAMES.contains(&name.as_str())
        || SENSITIVE_EXTENSIONS.contains(&extension.as_str())
        || stem == "secret"
        || stem == "secrets"
}
