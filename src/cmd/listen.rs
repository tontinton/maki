//! `maki serve --listen`: lets other machines reach the hosts of this one on a port. What a client
//! has to know for that is in one file, which `maki serve secret` shows.

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use color_eyre::Result;
use color_eyre::eyre::{Context, eyre};
use maki_storage::auth::{ListenAuth, load_listen_auth, save_listen_auth};
use maki_storage::{StateDir, println};
use rcgen::CertifiedKey;

use super::knock::{Secret, Token, encode, sum};

/// Nobody reads it. A client knows the certificate by its fingerprint.
const CERTIFICATE_NAME: &str = "maki";
const NO_AUTH: &str =
    "read the secret of this machine. To make a new one: `maki serve secret --new`";
const BROKEN_AUTH: &str = "the file with the secret is broken";
const NOT_SAVED: &str = "save the new secret";
const NO_KEY: &str = "make a key";
const NO_RANDOM: &str = "the system gives no random bytes";

/// `maki serve secret`
pub fn secret(state: &StateDir, new: bool) -> Result<()> {
    let auth = if new {
        renewed_auth(state)?
    } else {
        current_auth(state)?
    };
    println!("{}", secret_of(&auth)?.encode());
    Ok(())
}

/// What the file holds, made if there is none.
fn current_auth(state: &StateDir) -> Result<ListenAuth> {
    match load_listen_auth(state).context(NO_AUTH)? {
        Some(auth) => Ok(auth),
        None => renewed_auth(state),
    }
}

/// Another key too, since whoever read the file has the old one.
fn renewed_auth(state: &StateDir) -> Result<ListenAuth> {
    let mut token = Token::default();
    getrandom::fill(&mut token).map_err(|error| eyre!("{NO_RANDOM}: {error}"))?;
    let CertifiedKey { cert, signing_key } =
        rcgen::generate_simple_self_signed([CERTIFICATE_NAME.to_owned()]).context(NO_KEY)?;
    let auth = ListenAuth {
        key: encode(signing_key.serialize_der()),
        certificate: encode(cert.der()),
        token: encode(token),
    };
    save_listen_auth(state, &auth).context(NOT_SAVED)?;
    Ok(auth)
}

fn secret_of(auth: &ListenAuth) -> Result<Secret> {
    let token = decoded(&auth.token)?;
    Ok(Secret {
        token: token.try_into().map_err(|_| eyre!(BROKEN_AUTH))?,
        fingerprint: sum(&decoded(&auth.certificate)?),
    })
}

fn decoded(text: &str) -> Result<Vec<u8>> {
    URL_SAFE_NO_PAD.decode(text).context(BROKEN_AUTH)
}

#[cfg(test)]
mod tests {
    use tempfile::TempDir;

    use super::*;

    const SAME: &str = "a new secret kept something of the old one";

    fn state() -> (TempDir, StateDir) {
        let dir = TempDir::new().unwrap();
        let state = StateDir::from_path(dir.path().to_owned());
        (dir, state)
    }

    #[test]
    fn a_new_secret_has_another_key_and_token() {
        let (_dir, state) = state();
        let old = current_auth(&state).unwrap();

        secret(&state, true).unwrap();

        let new = current_auth(&state).unwrap();
        assert!(new.key != old.key, "{SAME}");
        assert!(new.token != old.token, "{SAME}");
        let (new, old) = (secret_of(&new).unwrap(), secret_of(&old).unwrap());
        assert_ne!(new.fingerprint, old.fingerprint, "{SAME}");
    }

    /// Else each start of the listener would lock everybody out.
    #[test]
    fn the_secret_stays_until_somebody_wants_a_new_one() {
        let (_dir, state) = state();
        let made = secret_of(&current_auth(&state).unwrap()).unwrap();

        secret(&state, false).unwrap();

        let kept = secret_of(&current_auth(&state).unwrap()).unwrap();
        assert_eq!(kept.encode(), made.encode());
    }
}
