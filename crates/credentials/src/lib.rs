//! What pillbox never moves, by name: the credential files its agents and vault
//! write, and the secret files a workspace may hold. Data only, no
//! dependencies, so the standalone session-packet crate reads the same table
//! as pillbox's agent registry (`AgentSpec::cred_sentinel`), the vault CA
//! (`src/vault/ca.rs`), the sandbox-entry scrub, workspace snapshots and the
//! execution path policy. Every exclusion pillbox applies is one of two rules
//! here: [`is_secret_dir`]/[`is_secret_file`] for a tree that leaves the host
//! (a sandbox or a snapshot store), and [`NEVER_PACKED`]/[`AGENT_CREDENTIALS`]
//! for what a session packet carries out of a box.

use std::fmt;
use std::path::Path;

/// An agent's credential file, relative to the agent home. Only this crate can
/// make one, and only through the `agent_credentials!` table, which also lists it in
/// [`AGENT_CREDENTIALS`]: every value of this type is in that list.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AgentCredential(&'static str);

impl AgentCredential {
    /// The path relative to the agent home, e.g. `.codex/auth.json`.
    pub const fn path(self) -> &'static str {
        self.0
    }

    /// The file's own name, e.g. `auth.json` for [`CODEX`].
    pub fn file_name(self) -> &'static str {
        self.0.rsplit('/').next().unwrap_or(self.0)
    }
}

impl AsRef<Path> for AgentCredential {
    fn as_ref(&self) -> &Path {
        Path::new(self.0)
    }
}

impl AsRef<str> for AgentCredential {
    fn as_ref(&self) -> &str {
        self.0
    }
}

impl fmt::Display for AgentCredential {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0)
    }
}

/// Defines each agent credential const and [`AGENT_CREDENTIALS`] from one
/// table, so a credential that is not in the list cannot be written.
macro_rules! agent_credentials {
    ($($(#[$doc:meta])* $name:ident = $path:literal;)+) => {
        $($(#[$doc])* pub const $name: AgentCredential = AgentCredential($path);)+
        /// Every agent credential, generated with the consts above.
        pub const AGENT_CREDENTIALS: &[AgentCredential] = &[$($name),+];
    };
}

agent_credentials! {
    /// Claude Code's OAuth credentials.
    CLAUDE = ".claude/.credentials.json";
    /// Codex's credentials (shared by `codex` and `codex-serve`).
    CODEX = ".codex/auth.json";
    /// opencode's SQLite database, where its OAuth tokens live.
    OPENCODE = ".local/share/opencode/opencode.db";
    /// Cursor's credentials.
    CURSOR = ".config/cursor/auth.json";
    /// pi's credentials.
    PI = ".pi/agent/auth.json";
    /// prime-agent's credentials.
    PRIME_AGENT = ".prime/agent/auth.json";
}

/// The vault's self-signed root CA certificate, in the vault directory.
pub const VAULT_CA_CERT: &str = "pillbox-vault-ca.crt";
/// The vault CA's private key, beside [`VAULT_CA_CERT`].
pub const VAULT_CA_KEY: &str = "pillbox-vault-ca.key";

/// Files whose basename the session packet leaves out of every tree it packs,
/// workspace included: Claude's OAuth file and the vault CA.
pub const NEVER_PACKED: &[&str] = &[CLAUDE.path(), VAULT_CA_CERT, VAULT_CA_KEY];

/// SQLite companions of a database file: an unflushed write (a token refresh
/// in WAL mode, say) lives in these, not in the database itself.
const SQLITE_SIDECARS: [&str; 3] = ["-wal", "-shm", "-journal"];

/// Is `name` a file a session packet leaves out? From every tree, the
/// basenames in [`NEVER_PACKED`]. From an agent home (`harness_tree`), also
/// every agent credential file and its SQLite sidecars. The secret-file rules
/// do not apply: a packet restores the workspace an agent left, checked-in key
/// fixtures included, and its bytes are pinned by the packet format.
pub fn is_never_packed(name: &str, harness_tree: bool) -> bool {
    NEVER_PACKED.iter().any(|p| basename(p) == name)
        || (harness_tree
            && AGENT_CREDENTIALS.iter().any(|p| {
                let sentinel = p.file_name();
                name == sentinel
                    || SQLITE_SIDECARS
                        .iter()
                        .any(|suffix| name.strip_suffix(suffix) == Some(sentinel))
            }))
}

/// Directories whose whole subtree never leaves the host: credential stores
/// with no business in a workspace. `.git` is deliberately absent; agents need
/// history.
pub const SECRET_DIRS: &[&str] = &[".ssh", ".aws", ".gnupg"];

/// Exact basenames of secret files.
pub const SECRET_FILE_NAMES: &[&str] = &[
    ".netrc",
    "_netrc",
    ".npmrc",
    ".pypirc",
    ".git-credentials",
    ".pgpass",
    "id_rsa",
    "id_dsa",
    "id_ecdsa",
    "id_ed25519",
];

/// Extensions of key material. `.key` may drop a legitimately named data file;
/// a stray private key in a sandbox is the worse outcome, and the vault, not
/// the workspace, is how a credential reaches an agent.
pub const SECRET_FILE_EXTS: &[&str] = &["pem", "key", "p12", "pfx"];

/// `.env.*` suffixes of shared templates, which are not secrets. Every other
/// `.env` or `.env.*` file is.
pub const ENV_TEMPLATE_SUFFIXES: &[&str] =
    &[".example", ".sample", ".template", ".dist", ".defaults"];

/// Is a directory named `name` a secret store whose subtree stays on the host?
pub fn is_secret_dir(name: &str) -> bool {
    SECRET_DIRS.contains(&name)
}

/// Is a file, symlink or other non-directory entry named `name` a secret that
/// stays on the host? Pillbox's own credential files ([`NEVER_PACKED`]) are
/// secrets here too.
pub fn is_secret_file(name: &str) -> bool {
    if SECRET_FILE_NAMES.contains(&name) || NEVER_PACKED.iter().any(|p| basename(p) == name) {
        return true;
    }
    if name
        .rsplit_once('.')
        .is_some_and(|(_, ext)| SECRET_FILE_EXTS.contains(&ext))
    {
        return true;
    }
    name == ".env"
        || (name.starts_with(".env.") && !ENV_TEMPLATE_SUFFIXES.iter().any(|s| name.ends_with(s)))
}

fn basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

/// [`is_secret_dir`] and [`is_secret_file`] as an ordered gitignore-style glob
/// list (the last matching glob wins; `!` excludes), for a walker that filters
/// by globs, such as rustic's backup. It says exactly what the two functions
/// say: the leading `*` keeps everything else, template re-includes follow the
/// `.env` excludes, and directories sharing a secret file's name are kept,
/// since a file rule never prunes a directory.
pub fn secret_globs() -> Vec<String> {
    let mut file_patterns: Vec<String> = SECRET_FILE_NAMES
        .iter()
        .copied()
        .chain(NEVER_PACKED.iter().map(|p| basename(p)))
        .map(escape_glob)
        .collect();
    file_patterns.extend(SECRET_FILE_EXTS.iter().map(|ext| format!("*.{ext}")));
    file_patterns.extend([".env".to_string(), ".env.*".to_string()]);

    let mut globs = vec!["*".to_string()];
    globs.extend(file_patterns.iter().map(|p| format!("!{p}")));
    // Only names that start `.env.` and end with a template suffix are
    // re-included. `.env.*` then the suffix spells that, except for a name
    // whose suffix begins right after `.env` (`.env.example`), so both forms.
    for suffix in ENV_TEMPLATE_SUFFIXES {
        let suffix = escape_glob(suffix);
        globs.push(format!(".env.*{suffix}"));
        globs.push(format!(".env{suffix}"));
    }
    // A key extension wins over a template suffix (`x.env.example.pem` is
    // still `*.pem`), so the extension excludes are restated after the
    // re-includes.
    globs.extend(SECRET_FILE_EXTS.iter().map(|ext| format!("!*.{ext}")));
    globs.extend(file_patterns.iter().map(|p| format!("{p}/")));
    globs.extend(SECRET_DIRS.iter().map(|d| format!("!{}/", escape_glob(d))));
    globs
}

fn escape_glob(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if matches!(c, '*' | '?' | '[' | ']' | '{' | '}' | '\\' | '!' | '#') {
            out.push('\\');
        }
        out.push(c);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn env_files_are_secret_except_templates() {
        for name in [".env", ".env.local", ".env.production", ".env.example.pem"] {
            assert!(is_secret_file(name), "{name}");
        }
        for name in [
            ".env.example",
            ".env.sample",
            ".env.template",
            ".env.dist",
            ".env.local.defaults",
            ".envrc",
        ] {
            assert!(!is_secret_file(name), "{name}");
        }
    }

    #[test]
    fn key_material_credential_files_and_pillbox_credentials_are_secret() {
        for name in [
            "server.pem",
            "privkey.key",
            "keystore.p12",
            "cert.pfx",
            "id_ed25519",
            "id_rsa",
            ".netrc",
            ".npmrc",
            ".pypirc",
            ".git-credentials",
            ".pgpass",
            ".credentials.json",
            VAULT_CA_CERT,
            VAULT_CA_KEY,
        ] {
            assert!(is_secret_file(name), "{name}");
        }
        for name in [
            "main.rs",
            "README.md",
            "Cargo.toml",
            "auth.json",
            "opencode.db",
            "key",
        ] {
            assert!(!is_secret_file(name), "{name}");
        }
    }

    #[test]
    fn only_credential_stores_are_secret_dirs() {
        for name in SECRET_DIRS {
            assert!(is_secret_dir(name));
        }
        for name in [".git", "node_modules", "target", ".env", "id_rsa"] {
            assert!(!is_secret_dir(name), "{name}");
        }
    }
}
