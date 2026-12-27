use omnisette::AnisetteConfiguration;
use plist::{Dictionary, Value};
use sha2::{Digest, Sha256};
use srp::groups::G2048;

use crate::Error;

use crate::auth::account::{build_gsa_headers, check_error, parse_response};
use crate::auth::anisette_data::AnisetteData;
use crate::auth::{
    Account, ChallengeRequest, ChallengeRequestBody, InitRequest, InitRequestBody, LoginState,
    RequestHeader, TrustedPhoneNumber, TwoFactorAction, TwoFactorMethod, TwoFactorRequest,
};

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

        let response = _self.login_email_pass(&username, &password).await?;
        _self
            .finish_login_from_state(&username, &password, response, tfa_closure)
            .await?;
        Ok(_self)
    }

    // iphone-control (#453): continue 2FA / finalization after `login_email_pass` succeeded,
    // allowing callers to retry `-29004` environment mismatch with fresh candidate Anisette states
    // and commit the accepted state to disk before waiting on interactive 2FA input.
    pub async fn finish_login_from_state<
        G: Fn(TwoFactorRequest) -> Result<TwoFactorAction, String>,
    >(
        &mut self,
        username: &str,
        password: &str,
        mut response: LoginState,
        tfa_closure: G,
    ) -> Result<(), Error> {
        // Cached so the caller can be offered an SMS fallback even when a trusted
        // device handled the push. Fetched lazily the first time 2FA is needed.
        let mut trusted_phone_numbers: Vec<TrustedPhoneNumber> = Vec::new();

        loop {
            match response {
                LoginState::NeedsDevice2FA => {
                    response = self.send_2fa_to_devices().await?;
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                }
                LoginState::Needs2FAVerification => {
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                    let request = TwoFactorRequest {
                        method: TwoFactorMethod::Device,
                        trusted_phone_numbers: trusted_phone_numbers.clone(),
                    };
                    match tfa_closure(request).map_err(|e| {
                        Error::AuthSrpWithMessage(0, format!("Failed to get 2FA code: {}", e))
                    })? {
                        TwoFactorAction::SubmitCode(code) => {
                            response = self.verify_2fa(code).await?
                        }
                        TwoFactorAction::SendSms(id) => {
                            response = self.send_sms_2fa_to_devices(id).await?
                        }
                    }
                }
                LoginState::NeedsSMS2FA => {
                    if trusted_phone_numbers.is_empty() {
                        if let Ok(extras) = self.get_auth_extras().await {
                            trusted_phone_numbers = extras.trusted_phone_numbers;
                        }
                    }
                    let id = trusted_phone_numbers.first().map(|p| p.id).unwrap_or(1);
                    response = self.send_sms_2fa_to_devices(id).await?;
                }
                LoginState::NeedsSMS2FAVerification(body) => {
                    let request = TwoFactorRequest {
                        method: TwoFactorMethod::Sms,
                        trusted_phone_numbers: trusted_phone_numbers.clone(),
                    };
                    match tfa_closure(request).map_err(|e| {
                        Error::AuthSrpWithMessage(0, format!("Failed to get SMS 2FA code: {}", e))
                    })? {
                        TwoFactorAction::SubmitCode(code) => {
                            response = self.verify_sms_2fa(code, body).await?
                        }
                        TwoFactorAction::SendSms(id) => {
                            response = self.send_sms_2fa_to_devices(id).await?
                        }
                    }
                }
                LoginState::NeedsLogin => {
                    response = self.login_email_pass(username, password).await?
                }
                LoginState::LoggedIn => return Ok(()),
                LoginState::NeedsExtraStep(step) => {
                    if self.get_pet().is_some() {
                        return Ok(());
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
    ) -> Result<LoginState, Error> {
        let username_for_spd = username.to_string().to_lowercase();
        let srp_client = srp::Client::<G2048, Sha256>::new_with_options(false);
        let a: Vec<u8> = (0..32).map(|_| rand::random::<u8>()).collect();
        let a_pub = srp_client.compute_public_ephemeral(&a);

        let anisette = self.get_anisette().await?;
        let gsa_headers = build_gsa_headers(&anisette)?;

        let header = RequestHeader {
            version: "1.0.1".to_string(),
        };
        let init_body = InitRequestBody {
            a_pub: plist::Value::Data(a_pub),
            cpd: anisette.to_plist(true, false, false)?,
            operation: "init".to_string(),
            ps: vec!["s2k".to_string(), "s2k_fo".to_string()],
            username: username_for_spd.clone(),
        };

        let init_packet = InitRequest {
            header: header.clone(),
            request: init_body,
        };

        let mut buffer = Vec::new();
        plist::to_writer_xml(&mut buffer, &init_packet)?;

        // iphone-control (#453): retry transient connection drops and 5xx hiccups on the
        // passwordless `o=init` step (Apple's GSA edge periodically drops connections / 503s).
        const INIT_RETRY_DELAYS: [std::time::Duration; 2] = [
            std::time::Duration::from_millis(500),
            std::time::Duration::from_secs(1),
        ];
        let mut attempt = 0usize;
        let res = loop {
            let res = self
                .client
                .post(&self.gsa_endpoint)
                .headers(gsa_headers.clone())
                .body(buffer.clone())
                .send()
                .await;
            match parse_response(res).await {
                Ok(dict) => break dict,
                Err(Error::Reqwest(_) | Error::GeneralHttpError { status: 500..=599, .. })
                    if attempt < INIT_RETRY_DELAYS.len() =>
                {
                    tokio::time::sleep(INIT_RETRY_DELAYS[attempt]).await;
                    attempt += 1;
                }
                Err(e) => return Err(e),
            }
        };
        check_error(&res)?;

        let salt = res.get("s").and_then(|v| v.as_data()).ok_or(Error::Parse)?;
        let b_pub = res.get("B").and_then(|v| v.as_data()).ok_or(Error::Parse)?;
        let iters = res
            .get("i")
            .and_then(|v| v.as_signed_integer())
            .and_then(|i| u32::try_from(i).ok())
            .filter(|&i| i > 0)
            .ok_or(Error::Parse)?;
        let c = res.get("c").and_then(|v| v.as_string()).ok_or(Error::Parse)?;

        let hashed_password = Sha256::digest(password.as_bytes());

        let mut password_buf = [0u8; 32];
        pbkdf2::pbkdf2::<hmac::Hmac<Sha256>>(
            &hashed_password,
            salt,
            iters,
            &mut password_buf,
        )?;

        let verifier = srp_client
            .process_reply(&a, username_for_spd.as_bytes(), &password_buf, salt, b_pub)
            .map_err(|_| Error::Parse)?;

        let challenge_body = ChallengeRequestBody {
            m: plist::Value::Data(verifier.proof().to_vec()),
            c: c.to_string(),
            cpd: anisette.to_plist(true, false, false)?,
            operation: "complete".to_string(),
            username: username_for_spd.clone(),
        };

        let challenge_packet = ChallengeRequest {
            header,
            request: challenge_body,
        };

        let mut buffer = Vec::new();
        plist::to_writer_xml(&mut buffer, &challenge_packet)?;

        let res = self
            .client
            .post(&self.gsa_endpoint)
            .headers(gsa_headers)
            .body(buffer)
            .send()
            .await;

        let res = parse_response(res).await?;
        check_error(&res)?;

        let m2 = res.get("M2").and_then(|v| v.as_data()).ok_or(Error::Parse)?;
        verifier.verify_server(m2).map_err(|_| Error::Parse)?;

        let spd_encrypted = res.get("spd").and_then(|v| v.as_data()).ok_or(Error::Parse)?;
        let spd_decrypted = super::decrypt_cbc(&verifier, spd_encrypted)?;
        let mut spd: Dictionary = plist::from_bytes(&spd_decrypted).map_err(|_| Error::Parse)?;

        if !spd.contains_key("appleId") {
            spd.insert(
                "appleId".to_string(),
                plist::Value::String(username_for_spd),
            );
        }

        self.spd = Some(spd);

        let status = res
            .get("Status")
            .and_then(|v| v.as_dictionary())
            .ok_or(Error::Parse)?;
        if let Some(Value::String(auth_type)) = status.get("au") {
            return match auth_type.as_str() {
                "trustedDeviceSecondaryAuth" => Ok(LoginState::NeedsDevice2FA),
                "secondaryAuth" => Ok(LoginState::NeedsSMS2FA),
                other => Ok(LoginState::NeedsExtraStep(other.to_string())),
            };
        }

        if status.get("hsc").and_then(|v| v.as_signed_integer()) == Some(409) {
            return Ok(LoginState::Needs2FAVerification);
        }

        Ok(LoginState::LoggedIn)
    }

    pub fn get_pet(&self) -> Option<String> {
        let base = self.spd.as_ref()?;
        let token = base.get("t")?.as_dictionary()?;
        token
            .get("com.apple.gs.idms.pet")?
            .as_dictionary()?
            .get("token")?
            .as_string()
            .map(str::to_owned)
    }

    pub fn get_name(&self) -> (String, String) {
        let Some(base) = self.spd.as_ref() else {
            return (String::new(), String::new());
        };
        let first = base
            .get("fn")
            .and_then(|v| v.as_string())
            .unwrap_or_default()
            .to_owned();
        let last = base
            .get("ln")
            .and_then(|v| v.as_string())
            .unwrap_or_default()
            .to_owned();
        (first, last)
    }

    pub async fn get_anisette(&self) -> Result<AnisetteData, Error> {
        let mut locked = self.anisette.lock().await;
        if locked.needs_refresh() {
            *locked = locked.refresh().await?;
        }
        Ok(locked.clone())
    }
}
