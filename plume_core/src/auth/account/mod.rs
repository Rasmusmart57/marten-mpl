mod login;
mod token;
mod two_factor_auth;

use aes::cipher::BlockModeDecrypt;
use cbc::cipher::{KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Response;
use sha2::Sha256;
use srp::ClientVerifier;

use crate::Error;

pub async fn parse_response(
    res: Result<Response, reqwest::Error>,
) -> Result<plist::Dictionary, Error> {
    // Marten, as Impactor 2.7.2: an answer that is not 2xx is said as that, with its status. Apple's 503 page was read as a plist
    // and failed as "plist error" (Impactor#283, #285), which said nothing of Apple refusing.
    // Marten: a plist Apple sends with such a status is still read, so its own error code (a wrong password, a locked account)
    // is not lost.
    let res = res?;
    let (status, url) = (res.status(), res.url().to_string());
    let text = res.text().await?;
    let res: plist::Dictionary = match plist::from_bytes(text.as_bytes()) {
        Ok(dict) => dict,
        Err(_) if !status.is_success() => return Err(Error::GeneralHttpError { url, status: status.as_u16() }),
        Err(e) => return Err(e.into()),
    };
    if !status.is_success() && res.get("Response").is_none() {
        return Err(Error::GeneralHttpError { url, status: status.as_u16() });
    }
    let res: plist::Value = res.get("Response").ok_or(Error::Parse)?.to_owned();
    match res {
        plist::Value::Dictionary(dict) => Ok(dict),
        _ => Err(crate::Error::Parse),
    }
}

/// Marten: the akd user agent of every GrandSlam (gsa.apple.com) sign-in and token request: the same current Mac the anisette
/// client names, as isideload sends it (iloader 2.4.3).
pub const GSA_USER_AGENT: &str = omnisette::adi_proxy::AKD_USER_AGENT;

pub fn check_error(res: &plist::Dictionary) -> Result<(), Error> {
    let res = match res.get("Status") {
        Some(plist::Value::Dictionary(d)) => d,
        _ => &res,
    };

    // Marten: an answer with no code at all is not read as a success, and does not panic.
    let code = res.get("ec").and_then(plist::Value::as_signed_integer).ok_or(Error::Parse)?;
    if code != 0 {
        let message = res.get("em").and_then(plist::Value::as_string).unwrap_or_default().to_owned();
        return Err(Error::AuthSrpWithMessage(code, message));
    }

    Ok(())
}

pub fn decrypt_cbc(usr: &ClientVerifier<Sha256>, data: &[u8]) -> Vec<u8> {
    let extra_data_key = create_session_key(usr, "extra data key:");
    let extra_data_iv = create_session_key(usr, "extra data iv:");
    let extra_data_iv = &extra_data_iv[..16];

    cbc::Decryptor::<aes::Aes256>::new_from_slices(&extra_data_key, extra_data_iv)
        .unwrap()
        .decrypt_padded_vec::<Pkcs7>(&data)
        .unwrap()
}

pub fn create_session_key(usr: &ClientVerifier<Sha256>, name: &str) -> Vec<u8> {
    Hmac::<Sha256>::new_from_slice(&usr.key())
        .unwrap()
        .chain_update(name.as_bytes())
        .finalize()
        .into_bytes()
        .to_vec()
}
