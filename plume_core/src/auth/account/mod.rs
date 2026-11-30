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
    let res: plist::Value = res.get("Response").unwrap().to_owned();
    match res {
        plist::Value::Dictionary(dict) => Ok(dict),
        _ => Err(crate::Error::Parse),
    }
}

/// Marten: the akd user agent the GrandSlam (gsa.apple.com) sign-in and token requests give, Impactor 2.7.2's (upstream's own,
/// macOS 10.14's akd). Kept apart from the anisette client identity on purpose: a current Mac in `CLIENT_INFO_HEADER` is what
/// cleared -22410, but bumping this user agent to match it (CFNetwork/3896 Darwin/27) drew a 403 from GsService2 (measured
/// 2026-11-30), while GsService2 accepts this one beside a current-Mac client info. Leave it until a sign-in says otherwise.
pub const GSA_USER_AGENT: &str = "akd/1.0 CFNetwork/978.0.7 Darwin/18.7.0";

pub fn check_error(res: &plist::Dictionary) -> Result<(), Error> {
    let res = match res.get("Status") {
        Some(plist::Value::Dictionary(d)) => d,
        _ => &res,
    };

    if res.get("ec").unwrap().as_signed_integer().unwrap() != 0 {
        return Err(Error::AuthSrpWithMessage(
            res.get("ec").unwrap().as_signed_integer().unwrap().into(),
            res.get("em").unwrap().as_string().unwrap().to_owned(),
        ));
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
