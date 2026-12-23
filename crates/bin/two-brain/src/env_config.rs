//! Single source of truth for runtime environment variable lookups in the `2brain` CLI
//! (`Slice G`: eliminates scattered raw `std::env::var` calls across subcommands while keeping
//! zero external config crates and preserving `O_NOFOLLOW` file-secret confinement).

use std::env::VarError;
use std::path::PathBuf;

/// Resolve the 2brain home directory (`$2BRAIN_HOME` or `$HOME/.2brain`), delegating to `tb-ipc`.
#[must_use]
pub(crate) fn two_brain_home_dir() -> Option<PathBuf> {
    tb_ipc::two_brain_home_dir()
}

/// Return `true` when `TWOBRAIN_IN_PROCESS` forces read-only CLI commands to bypass daemon IPC.
#[must_use]
pub(crate) fn force_in_process() -> bool {
    std::env::var_os("TWOBRAIN_IN_PROCESS")
        .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
}

/// Read optional Streamable HTTP bearer token from `TWOBRAIN_HTTP_TOKEN`, failing closed on
/// empty or non-UTF-8 values.
pub(crate) fn http_bearer_token() -> Result<Option<String>, String> {
    parse_http_token_var(std::env::var("TWOBRAIN_HTTP_TOKEN"))
}

fn parse_http_token_var(res: Result<String, VarError>) -> Result<Option<String>, String> {
    match res {
        Ok(raw) => {
            let token = raw.trim_end_matches(['\r', '\n']).to_owned();
            if token.trim().is_empty() {
                return Err("TWOBRAIN_HTTP_TOKEN is set but empty".to_owned());
            }
            Ok(Some(token))
        }
        Err(VarError::NotPresent) => Ok(None),
        Err(VarError::NotUnicode(_)) => Err("TWOBRAIN_HTTP_TOKEN is not valid UTF-8".to_owned()),
    }
}

/// Read a trimmed non-empty UTF-8 environment variable, returning `None` if unset or blank.
#[cfg(feature = "gardener")]
#[must_use]
pub(crate) fn nonempty_var(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Read a secret from `name`, always failing closed on non-UTF-8 values, treating unset or
/// whitespace-only values identically (`Err` when `required`, `Ok(None)` otherwise).
#[cfg(feature = "gardener")]
pub(crate) fn secret_var(name: &str, required: bool) -> Result<Option<String>, String> {
    parse_secret_var(name, std::env::var(name), required)
}

#[cfg(any(feature = "gardener", test))]
fn parse_secret_var(
    name: &str,
    res: Result<String, VarError>,
    required: bool,
) -> Result<Option<String>, String> {
    match res {
        Ok(raw) if !raw.trim().is_empty() => Ok(Some(raw.trim().to_owned())),
        Ok(_) | Err(VarError::NotPresent) => {
            if required {
                Err(format!(
                    "missing required API key env var '{name}' (or pass --api-key-file)"
                ))
            } else {
                Ok(None)
            }
        }
        Err(VarError::NotUnicode(_)) => Err(format!("env var '{name}' is not valid UTF-8")),
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;

    #[test]
    fn wave52c_env_config_secret_and_http_token_parsing_fail_closed() {
        assert_eq!(parse_http_token_var(Err(VarError::NotPresent)), Ok(None));
        assert!(parse_http_token_var(Ok("  \n".to_owned())).is_err());
        assert_eq!(
            parse_http_token_var(Ok("tok-123\r\n".to_owned())),
            Ok(Some("tok-123".to_owned()))
        );
        assert!(parse_http_token_var(Err(VarError::NotUnicode(OsString::new()))).is_err());

        assert_eq!(parse_secret_var("K", Ok("   ".to_owned()), false), Ok(None));
        assert!(parse_secret_var("K", Ok("   ".to_owned()), true).is_err());
        assert!(parse_secret_var("K", Err(VarError::NotUnicode(OsString::new())), false).is_err());
        assert_eq!(
            parse_secret_var("K", Ok(" secret ".to_owned()), true),
            Ok(Some("secret".to_owned()))
        );
    }
}
