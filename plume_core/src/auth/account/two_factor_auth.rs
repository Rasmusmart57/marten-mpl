use std::str::FromStr;

use crate::Error;
use base64::{Engine, engine::general_purpose};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};

use crate::auth::{Account, AuthenticationExtras, LoginState, PhoneNumber, VerifyBody, VerifyCode};

/// Apple's "Incorrect verification code", from both the device and the SMS check.
const WRONG_CODE: i64 = -21669;

/// The first `serviceErrors` entry of a two-factor answer, as (code, message).
fn service_error(text: &str) -> Option<(String, String)> {
    let json: serde_json::Value = serde_json::from_str(text).ok()?;
    let first = json.get("serviceErrors")?.as_array()?.first()?;
    let code = first.get("code")?.as_str()?.to_string();
    let message = first.get("message").and_then(|m| m.as_str()).unwrap_or_default().to_string();
    Some((code, message))
}

fn service_error_text(text: &str) -> String {
    match service_error(text) {
        Some((code, message)) => format!("{code} {message}"),
        None => text.chars().take(300).collect(),
    }
}

impl Account {
    pub async fn send_2fa_to_devices(&self) -> Result<LoginState, Error> {
        let headers = self.build_2fa_headers(false).await?;

        let res = self
            .client
            .get("https://gsa.apple.com/auth/verify/trusteddevice")
            .headers(headers)
            .send()
            .await?;

        let status_code = res.status();

        if !status_code.is_success() {
            return Err(Error::AuthSrpWithMessage(
                status_code.as_u16() as i64,
                "Failed to send 2FA to devices".to_string(),
            ));
        }

        return Ok(LoginState::Needs2FAVerification);
    }

    pub async fn send_sms_2fa_to_devices(&self, phone_id: u32) -> Result<LoginState, Error> {
        let headers = self.build_2fa_headers(true).await?;

        let body = VerifyBody {
            phone_number: PhoneNumber { id: phone_id },
            mode: "sms".to_string(),
            security_code: None,
        };

        let res = self
            .client
            .put("https://gsa.apple.com/auth/verify/phone")
            .headers(headers)
            .json(&body)
            .send()
            .await?;

        let status_code = res.status();

        if !status_code.is_success() {
            let text = res.text().await.unwrap_or_default();
            // Marten, as isideload: 412 is a code already sent and still waiting, -22979/-22981 Apple refusing to send another
            // while the last one is valid. Either way the code the person has is the one to type, so no error.
            let code = service_error(&text).map(|(code, _)| code);
            if status_code.as_u16() == 412 || matches!(code.as_deref(), Some("-22979" | "-22981")) {
                return Ok(LoginState::NeedsSMS2FAVerification(body));
            }
            return Err(Error::AuthSrpWithMessage(
                status_code.as_u16() as i64,
                format!("Failed to send SMS 2FA to devices: {}", service_error_text(&text)),
            ));
        }

        return Ok(LoginState::NeedsSMS2FAVerification(body));
    }

    pub async fn get_auth_extras(&self) -> Result<AuthenticationExtras, Error> {
        let headers = self.build_2fa_headers(true).await?;

        let req = self
            .client
            .get("https://gsa.apple.com/auth")
            .headers(headers)
            .header("Accept", "application/json")
            .send()
            .await?;
        let status = req.status().as_u16();
        let mut new_state = req.json::<AuthenticationExtras>().await?;
        // Marten: with no number in the answer there is no text to wait for (upstream took the first one unasked and panicked).
        if let (201, Some(id)) = (status, new_state.trusted_phone_numbers.first().map(|p| p.id)) {
            new_state.new_state = Some(LoginState::NeedsSMS2FAVerification(VerifyBody {
                phone_number: PhoneNumber { id },
                mode: "sms".to_string(),
                security_code: None,
            }));
        }

        Ok(new_state)
    }

    pub async fn verify_2fa(&self, code: String) -> Result<LoginState, Error> {
        let headers = self.build_2fa_headers(false).await?;
        let res = self
            .client
            .get("https://gsa.apple.com/grandslam/GsService2/validate")
            .headers(headers)
            .header(
                HeaderName::from_str("security-code").unwrap(),
                // Marten: what cannot be a header is not a code either.
                HeaderValue::from_str(&code).map_err(|_| Error::Bad2faCode)?,
            )
            .send()
            .await?;

        let (status, url) = (res.status().as_u16(), res.url().to_string());
        let res: plist::Dictionary = plist::from_bytes(res.text().await?.as_bytes())
            .map_err(|_| Error::GeneralHttpError { url, status })?;

        match super::check_error(&res) {
            Err(Error::AuthSrpWithMessage(WRONG_CODE, _)) => Err(Error::Bad2faCode),
            other => other.map(|_| LoginState::NeedsLogin),
        }
    }

    pub async fn verify_sms_2fa(
        &self,
        code: String,
        mut body: VerifyBody,
    ) -> Result<LoginState, Error> {
        let headers = self.build_2fa_headers(true).await?;
        body.security_code = Some(VerifyCode { code });
        let res = self
            .client
            .post("https://gsa.apple.com/auth/verify/phone/securitycode")
            .headers(headers)
            .json(&body)
            .send()
            .await?;

        let status_code = res.status();

        if !status_code.is_success() {
            let text = res.text().await.unwrap_or_default();
            if service_error(&text).is_some_and(|(code, _)| code == WRONG_CODE.to_string()) {
                return Err(Error::Bad2faCode);
            }
            // Marten: any other refusal (a locked or expired code, a 423) is said in Apple's words, not as a wrong code.
            return Err(Error::AuthSrpWithMessage(status_code.as_u16() as i64, service_error_text(&text)));
        }

        Ok(LoginState::NeedsLogin)
    }

    async fn build_2fa_headers(&self, sms: bool) -> Result<HeaderMap, Error> {
        let spd = self.spd.as_ref().unwrap();
        let dsid = spd.get("adsid").unwrap().as_string().unwrap();
        let token = spd.get("GsIdmsToken").unwrap().as_string().unwrap();

        let identity_token = general_purpose::STANDARD.encode(format!("{}:{}", dsid, token));

        let mut headers = HeaderMap::new();
        let valid_anisette = self.get_anisette().await?;
        for (k, v) in valid_anisette.generate_headers(false, true, true) {
            headers.insert(
                HeaderName::from_bytes(k.as_bytes()).unwrap(),
                HeaderValue::from_str(&v).unwrap(),
            );
        }
        if !sms {
            headers.insert("Content-Type", HeaderValue::from_static("text/x-xml-plist"));
            headers.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
        } else {
            headers.insert("Content-Type", HeaderValue::from_static("application/json"));
            headers.insert("Accept", HeaderValue::from_static("application/json"));
        }
        // Marten: "Xcode", as upstream and Impactor 2.7.2 send it (AltSign's identity from 2026-10-13 to 2026-11-03, `GSA_USER_AGENT`).
        headers.insert("User-Agent", HeaderValue::from_static("Xcode"));
        headers.insert("Accept-Language", HeaderValue::from_static("en-us"));
        headers.append(
            "X-Apple-Identity-Token",
            HeaderValue::from_str(&identity_token).unwrap(),
        );

        if let Ok(locale) = valid_anisette.get_header("x-apple-locale") {
            headers.insert("Loc", HeaderValue::from_str(&locale).unwrap());
        }

        Ok(headers)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_service_error_is_read_from_apples_answer() {
        let text = r#"{"serviceErrors":[{"code":"-21669","title":"Incorrect Code","message":"Incorrect verification code."}]}"#;
        assert_eq!(service_error(text), Some(("-21669".to_string(), "Incorrect verification code.".to_string())));
        assert_eq!(service_error_text(text), "-21669 Incorrect verification code.");
        assert_eq!(service_error("<html>"), None);
        assert_eq!(service_error_text("<html>"), "<html>");
    }
}
