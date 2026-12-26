use omnisette::AnisetteConfiguration;
use plist::{Dictionary, Value};
use reqwest::header::{HeaderMap, HeaderValue};
use sha2::{Digest, Sha256};
use srp::groups::G2048;
use tokio::task::JoinSet;

use crate::Error;

use crate::auth::account::{check_error, parse_response};
use crate::auth::anisette_data::AnisetteData;
use crate::auth::{
    Account, ChallengeRequest, ChallengeRequestBody, GSA_ENDPOINT, InitRequest, InitRequestBody,
    LoginState, RequestHeader, TrustedPhoneNumber, TwoFactorAction, TwoFactorMethod,
    TwoFactorRequest,
};

#[macro_export]
macro_rules! plist_get_string {
    ($base:expr, $( $path:literal )+, $final_key:literal) => {{
        let mut current_val = $base;
        $(
            current_val = current_val
                .get($path)
                .expect(concat!("Missing dictionary key: ", $path))
                .as_dictionary()
                .expect(concat!("Key value is not a dictionary: ", $path));
        )+
        current_val
            .get($final_key)
            .expect(concat!("Missing string key: ", $final_key))
            .as_string()
            .expect(concat!("Value is not a string: ", $final_key))
            .to_string()
    }};

    ($base:expr, $key:literal) => {{
        $base
            .get($key)
            .expect(concat!("Missing key: ", $key))
            .as_string()
            .expect(concat!("Value is not a string: ", $key))
            .to_string()
    }};
}

/// Marten: Apple's "This action could not be completed due to possible environment mismatch", said of the machine identity at the
/// sign-in's first step since 2026-12-22 (SideStore/SideStore#1842, nab138/iloader#1591).
const IDENTITY_REFUSED: i64 = -29004;
/// How many new identities one sign-in may try after the computer's own; no first step holds the password. Apple took 9 of 72 new
/// ones on 2026-12-26, so all sixty are refused about once in three thousand sign-ins, once in 180 at the 27 of 326 SideInstaller
/// saw the day before.
const NEW_IDENTITIES: usize = 60;
/// How many of them are made at the same time: one takes about two seconds to make and a quarter of one to ask about.
const MADE_AT_ONCE: usize = 4;

impl Account {
    pub async fn login(
        appleid_closure: impl Fn() -> Result<(String, String), String>,
        tfa_closure: impl Fn(TwoFactorRequest) -> Result<TwoFactorAction, String>,
        config: AnisetteConfiguration,
    ) -> Result<Account, Error> {
        let anisette = AnisetteData::new(config).await?;
        Account::login_with_anisette(appleid_closure, tfa_closure, anisette).await
    }

    pub async fn login_with_anisette<
        F: Fn() -> Result<(String, String), String>,
        G: Fn(TwoFactorRequest) -> Result<TwoFactorAction, String>,
    >(
        appleid_closure: F,
        tfa_closure: G,
        anisette: AnisetteData,
    ) -> Result<Account, Error> {
        let mut _self = Account::new_with_anisette(anisette)?;
        let (username, password) = appleid_closure().map_err(|e| {
            Error::AuthSrpWithMessage(0, format!("Failed to get Apple ID credentials: {}", e))
        })?;

        let mut response = _self.login_email_pass(&username, &password, NEW_IDENTITIES).await?;
        // Cached so the caller can be offered an SMS fallback even when a trusted
        // device handled the push. Fetched lazily the first time 2FA is needed.
        let mut trusted_phone_numbers: Vec<TrustedPhoneNumber> = Vec::new();
        let mut wrong_codes = 0;
        // Marten: whether the last code typed was wrong, so the caller can say why it asks again.
        let mut last_was_wrong = false;

        loop {
            match response {
                LoginState::NeedsDevice2FA => {
                    // Marten, as isideload: the numbers are read before the push, so the code on the devices is the last one asked.
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = _self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                    response = _self.send_2fa_to_devices().await?;
                }
                LoginState::Needs2FAVerification => {
                    // Marten, as Impactor 2.7.2: a 409 (below) reaches this without the device step, so the numbers are fetched here.
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = _self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                    let request = TwoFactorRequest {
                        method: TwoFactorMethod::Device,
                        trusted_phone_numbers: trusted_phone_numbers.clone(),
                        wrong_code: last_was_wrong,
                    };
                    match tfa_closure(request).map_err(|e| {
                        Error::AuthSrpWithMessage(0, format!("Failed to get 2FA code: {}", e))
                    })? {
                        TwoFactorAction::SubmitCode(code) => {
                            let before = wrong_codes;
                            response = retry_wrong_code(_self.verify_2fa(code).await, &mut wrong_codes, LoginState::Needs2FAVerification)?;
                            last_was_wrong = wrong_codes > before;
                        }
                        TwoFactorAction::SendSms(id) => {
                            response = _self.send_sms_2fa_to_devices(id).await?
                        }
                    }
                }
                LoginState::NeedsSMS2FA => {
                    // Marten: Apple's /auth answers 201 when it has just texted a code itself (get_auth_extras). Asking for another
                    // then sent a second text at once, and the first code, the one typed, no longer worked (Bad2faCode).
                    let mut already_sent = None;
                    if let Ok(extras) = _self.get_auth_extras().await {
                        if trusted_phone_numbers.is_empty() {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                        already_sent = extras.new_state;
                    }
                    response = match already_sent {
                        Some(state) => state,
                        None => {
                            let id = trusted_phone_numbers.first().map(|p| p.id).unwrap_or(1);
                            _self.send_sms_2fa_to_devices(id).await?
                        }
                    };
                }
                LoginState::NeedsSMS2FAVerification(body) => {
                    let request = TwoFactorRequest {
                        method: TwoFactorMethod::Sms,
                        trusted_phone_numbers: trusted_phone_numbers.clone(),
                        wrong_code: last_was_wrong,
                    };
                    match tfa_closure(request).map_err(|e| {
                        Error::AuthSrpWithMessage(
                            0,
                            format!("Failed to get SMS 2FA code: {}", e),
                        )
                    })? {
                        TwoFactorAction::SubmitCode(code) => {
                            let again = LoginState::NeedsSMS2FAVerification(body.clone());
                            let before = wrong_codes;
                            response = retry_wrong_code(_self.verify_sms_2fa(code, body).await, &mut wrong_codes, again)?;
                            last_was_wrong = wrong_codes > before;
                        }
                        TwoFactorAction::SendSms(id) => {
                            response = _self.send_sms_2fa_to_devices(id).await?
                        }
                    }
                }
                LoginState::NeedsLogin => {
                    // Marten: no new identity here, Apple has just taken a two-factor code for this one and would ask for another.
                    response = _self.login_email_pass(&username, &password, 0).await?
                }
                LoginState::LoggedIn => return Ok(_self),
                LoginState::NeedsExtraStep(step) => {
                    if _self.get_pet().is_some() {
                        return Ok(_self);
                    } else {
                        return Err(Error::ExtraStep(step));
                    }
                }
            }
        }
    }

    pub async fn login_email_pass(
        &mut self,
        username: &str,
        password: &str,
        new_identities: usize,
    ) -> Result<LoginState, Error> {
        let username_for_spd = username.to_string().to_lowercase();
        let srp_client = srp::Client::<G2048, Sha256>::new_with_options(false);
        let a: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
        let a_pub = srp_client.compute_public_ephemeral(&a);

        // Marten: a refused machine identity is replaced here, before the password is used. The new one is written to disk when
        // the whole sign-in is through (`DeveloperSession::keep_identity`).
        let config = self.anisette.lock().await.config.clone();
        let first = with_accepted_identity(
            new_identities,
            async || self.first_step(&username_for_spd, &a_pub).await,
            || AnisetteData::with_new_identity(config.clone()),
            async |new| *self.anisette.lock().await = new,
        )
        .await?;
        let FirstStep { res, anisette, mut gsa_headers, header } = first;

        // Marten: an answer without what it should hold is an error. A panic ends the whole helper with nothing said.
        let salt = res.get("s").and_then(Value::as_data).ok_or(Error::Parse)?;
        let b_pub = res.get("B").and_then(Value::as_data).ok_or(Error::Parse)?;
        let iters = res.get("i").and_then(Value::as_signed_integer).ok_or(Error::Parse)?;
        let c = res.get("c").and_then(Value::as_string).ok_or(Error::Parse)?;

        // Marten: Apple names the password protocol it wants in "sp". For "s2k_fo" the SHA-256 of the password goes into
        // PBKDF2 as its lowercase hex text, for "s2k" as raw bytes (AltSign's GSAContext.makeX, Apple's AuthKit). Upstream
        // always used the raw bytes, so an account Apple asks "s2k_fo" of (seen with Advanced Data Protection on,
        // 2026-10-13) sent a proof Apple refuses.
        let protocol = res.get("sp").and_then(|v| v.as_string()).unwrap_or("s2k").to_string();
        log::debug!("Apple asked for password protocol {protocol}");
        let digest = Sha256::digest(password.as_bytes());
        let hashed_password: Vec<u8> = if protocol == "s2k_fo" { hex::encode(digest).into_bytes() } else { digest.to_vec() };

        let mut password_buf = [0u8; 32];
        pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(
            &hashed_password,
            salt,
            iters as u32,
            &mut password_buf,
        )?;

        let verifier = srp_client
            .process_reply(&a, username_for_spd.as_bytes(), &password_buf, salt, b_pub)
            .map_err(|_| Error::Parse)?;

        let challenge_body = ChallengeRequestBody {
            m: plist::Value::Data(verifier.proof().to_vec()),
            c: c.to_string(),
            cpd: anisette.to_plist(true, false, false),
            operation: "complete".to_string(),
            username: username_for_spd.clone(),
        };

        let challenge_packet = ChallengeRequest {
            header,
            request: challenge_body,
        };

        let mut buffer = Vec::new();
        plist::to_writer_xml(&mut buffer, &challenge_packet)?;

        gsa_headers.insert("Connection", HeaderValue::from_static("close"));

        let res = self
            .client
            .post(GSA_ENDPOINT)
            .headers(gsa_headers)
            .body(buffer)
            .send()
            .await;

        let res = parse_response(res).await?;
        check_error(&res).inspect_err(|e| log::warn!("Apple refused the password proof: {e:?}"))?;

        let m2 = res.get("M2").and_then(Value::as_data).ok_or(Error::Parse)?;
        verifier.verify_server(m2).map_err(|_| Error::Parse)?;

        let spd_encrypted = res.get("spd").and_then(Value::as_data).ok_or(Error::Parse)?;
        let spd_decrypted = super::decrypt_cbc(&verifier, spd_encrypted);
        let mut spd: Dictionary = plist::from_bytes(&spd_decrypted)?;

        if !spd.contains_key("appleId") {
            spd.insert(
                "appleId".to_string(),
                plist::Value::String(username_for_spd),
            );
        }

        self.spd = Some(spd);

        let status = res.get("Status").and_then(Value::as_dictionary).ok_or(Error::Parse)?;
        if let Some(Value::String(auth_type)) = status.get("au") {
            return match auth_type.as_str() {
                "trustedDeviceSecondaryAuth" => Ok(LoginState::NeedsDevice2FA),
                "secondaryAuth" => Ok(LoginState::NeedsSMS2FA),
                other => Ok(LoginState::NeedsExtraStep(other.to_string())),
            };
        }

        // Marten, as Impactor 2.7.2: hsc 409 is Apple waiting for a two-factor code it has already sent, not a finished sign-in.
        if status.get("hsc").and_then(|v| v.as_signed_integer()) == Some(409) {
            return Ok(LoginState::Needs2FAVerification);
        }

        Ok(LoginState::LoggedIn)
    }

    /// Marten: the sign-in's first step (SRP init), in a function of its own so it can be asked again under another identity.
    async fn first_step(&self, username: &str, a_pub: &[u8]) -> Result<FirstStep, Error> {
        let anisette = self.get_anisette().await?;

        let mut gsa_headers = HeaderMap::new();
        gsa_headers.insert(
            "Content-Type",
            HeaderValue::from_str("text/x-xml-plist").unwrap(),
        );
        gsa_headers.insert("Accept", HeaderValue::from_str("*/*").unwrap());
        gsa_headers.insert(
            "User-Agent",
            HeaderValue::from_static(super::GSA_USER_AGENT),
        );
        gsa_headers.insert(
            "X-MMe-Client-Info",
            HeaderValue::from_str(&anisette.get_header("x-mme-client-info")?).unwrap(),
        );
        // Marten: the app's name, in both steps. Since 2026-12-25 Apple answers -20970 to other tools' requests without one, before
        // it looks at the account (altstoreio/AltStore#1922). Not yet to ours, measured with and without on 2026-12-26.
        gsa_headers.insert("X-Apple-Client-App-Name", HeaderValue::from_static("Xcode"));

        let header = RequestHeader {
            version: "1.0.1".to_string(),
        };
        let init_body = InitRequestBody {
            a_pub: plist::Value::Data(a_pub.to_vec()),
            cpd: anisette.to_plist(true, false, false),
            operation: "init".to_string(),
            ps: vec!["s2k".to_string(), "s2k_fo".to_string()],
            username: username.to_string(),
        };

        let init_packet = InitRequest {
            header: header.clone(),
            request: init_body,
        };

        let mut buffer = Vec::new();
        plist::to_writer_xml(&mut buffer, &init_packet)?;

        let res = self
            .client
            .post(GSA_ENDPOINT)
            .headers(gsa_headers.clone())
            .body(buffer)
            .send()
            .await;

        let res = parse_response(res).await?;
        // Marten: say which step Apple refused, so a sign-in error points at the start (before the password is used) or at
        // the proof (the password and its protocol).
        check_error(&res).inspect_err(|e| log::warn!("Apple refused the sign-in's first step: {e:?}"))?;
        Ok(FirstStep { res, anisette, gsa_headers, header })
    }

    pub fn get_pet(&self) -> Option<String> {
        let base = self.spd.as_ref().unwrap();
        let token = base.get("t")?.as_dictionary()?;

        Some(plist_get_string!(token, "com.apple.gs.idms.pet", "token"))
    }

    pub fn get_name(&self) -> (String, String) {
        let base = self.spd.as_ref().unwrap();
        (plist_get_string!(base, "fn"), plist_get_string!(base, "ln"))
    }

    pub async fn get_anisette(&self) -> Result<AnisetteData, Error> {
        let mut locked = self.anisette.lock().await;
        if locked.needs_refresh() {
            *locked = locked.refresh().await?;
        }
        Ok(locked.clone())
    }
}

/// Marten: Apple's answer to the sign-in's first step, and what the second one sends again.
struct FirstStep {
    res: Dictionary,
    anisette: AnisetteData,
    gsa_headers: HeaderMap,
    header: RequestHeader,
}

/// Marten: `ask`, and when Apple refuses the machine identity itself, again under each new one from `make`, at most `limit`. They
/// are made a few at a time and asked about one by one, as they come. Any other answer ends it, and so does nothing but failures
/// from `make` (the anisette server is down).
async fn with_accepted_identity<T, I, Making>(
    limit: usize,
    ask: impl AsyncFn() -> Result<T, Error>,
    make: impl Fn() -> Making,
    adopt: impl AsyncFn(I),
) -> Result<T, Error>
where
    I: Send + 'static,
    Making: Future<Output = Result<I, Error>> + Send + 'static,
{
    let mut answer = ask().await;
    let mut to_make = limit;
    let mut making = JoinSet::new();
    let (mut asked, mut failed) = (0, 0);
    while matches!(answer, Err(Error::AuthSrpWithMessage(IDENTITY_REFUSED, _))) {
        while making.len() < MADE_AT_ONCE && to_make > 0 {
            making.spawn(make());
            to_make -= 1;
        }
        match making.join_next().await {
            Some(Ok(Ok(new))) => {
                failed = 0;
                asked += 1;
                log::warn!("Apple refused this computer's identity; trying a new one ({asked} of {limit})");
                adopt(new).await;
                answer = ask().await;
            }
            Some(Ok(Err(e))) => {
                failed += 1;
                log::warn!("A new identity could not be made: {e:?}");
                if failed == MADE_AT_ONCE {
                    return Err(e);
                }
            }
            Some(Err(_)) => {}
            None => break,
        }
    }
    answer
}

/// Marten, as isideload: a mistyped two-factor code asks for the code again, up to three times, instead of ending the sign-in.
fn retry_wrong_code(result: Result<LoginState, Error>, wrong_codes: &mut u32, again: LoginState) -> Result<LoginState, Error> {
    match result {
        Err(Error::Bad2faCode) if *wrong_codes < 2 => {
            *wrong_codes += 1;
            Ok(again)
        }
        other => other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::Cell;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};

    /// Runs the first step against `answers`, one Apple code a try (0 is accepted), with `makes` saying whether each new identity
    /// can be made (all can after its end). Returns the tries, the most identities being made at once and what came of it.
    async fn tried(limit: usize, answers: &[i64], makes: &[bool]) -> (usize, usize, Result<(), Error>) {
        let (tries, started) = (Cell::new(0), Cell::new(0));
        let (now, most) = (Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
        let result = with_accepted_identity(
            limit,
            async || {
                let code = answers[tries.get()];
                tries.set(tries.get() + 1);
                if code == 0 { Ok(()) } else { Err(Error::AuthSrpWithMessage(code, String::new())) }
            },
            || {
                let can = makes.get(started.get()).copied().unwrap_or(true);
                started.set(started.get() + 1);
                let (now, most) = (now.clone(), most.clone());
                async move {
                    most.fetch_max(now.fetch_add(1, SeqCst) + 1, SeqCst);
                    tokio::task::yield_now().await;
                    now.fetch_sub(1, SeqCst);
                    if can { Ok(()) } else { Err(Error::Parse) }
                }
            },
            async |()| (),
        )
        .await;
        (tries.get(), most.load(SeqCst), result)
    }

    #[tokio::test]
    async fn a_refused_identity_is_replaced_until_one_is_taken_or_the_limit() {
        assert!(matches!(tried(NEW_IDENTITIES, &[0], &[]).await, (1, 0, Ok(()))), "an accepted identity is left alone");
        assert!(matches!(tried(NEW_IDENTITIES, &[-29004, 0], &[]).await, (2, MADE_AT_ONCE, Ok(()))));
        let mut last_taken = [-29004; NEW_IDENTITIES + 1];
        last_taken[NEW_IDENTITIES] = 0;
        assert!(matches!(tried(NEW_IDENTITIES, &last_taken, &[]).await, (61, MADE_AT_ONCE, Ok(()))));
        assert!(matches!(tried(NEW_IDENTITIES, &[-29004; 99], &[]).await, (61, _, Err(Error::AuthSrpWithMessage(-29004, _)))));
        assert!(matches!(tried(0, &[-29004, 0], &[]).await, (1, 0, Err(_))), "none once a two-factor code was taken");
    }

    #[tokio::test]
    async fn another_refusal_makes_no_new_identity() {
        for code in [-22406, -20209, -80045, -22410, -20970] {
            assert!(matches!(tried(NEW_IDENTITIES, &[code, 0], &[]).await, (1, 0, Err(_))), "{code}");
        }
        assert!(matches!(tried(NEW_IDENTITIES, &[-29004, -22406, 0], &[]).await, (2, _, Err(Error::AuthSrpWithMessage(-22406, _)))));
    }

    #[tokio::test]
    async fn an_identity_that_cannot_be_made_is_passed_over_until_none_can() {
        assert!(matches!(tried(NEW_IDENTITIES, &[-29004, 0], &[false, false, false]).await, (2, _, Ok(()))));
        assert!(matches!(tried(NEW_IDENTITIES, &[-29004, 0], &[false; 60]).await, (1, _, Err(Error::Parse))), "the server is down");
    }

    #[test]
    fn a_wrong_code_is_asked_again_twice_then_ends_the_sign_in() {
        let mut wrong = 0;
        for _ in 0..2 {
            let state = retry_wrong_code(Err(Error::Bad2faCode), &mut wrong, LoginState::Needs2FAVerification);
            assert!(matches!(state, Ok(LoginState::Needs2FAVerification)));
        }
        let state = retry_wrong_code(Err(Error::Bad2faCode), &mut wrong, LoginState::Needs2FAVerification);
        assert!(matches!(state, Err(Error::Bad2faCode)));
        let state = retry_wrong_code(Ok(LoginState::NeedsLogin), &mut wrong, LoginState::Needs2FAVerification);
        assert!(matches!(state, Ok(LoginState::NeedsLogin)));
    }
}
