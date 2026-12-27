use std::collections::HashMap;
use std::time::SystemTime;

use omnisette::{AnisetteConfiguration, AnisetteHeaders};

use crate::Error;

#[derive(Debug, Clone)]
pub struct AnisetteData {
    pub base_headers: HashMap<String, String>,
    // iphone-control (#453): User-Agent matching `X-Mme-Client-Info` from the anisette provider.
    pub user_agent: Option<String>,
    pub generated_at: SystemTime,
    pub config: AnisetteConfiguration,
}

impl AnisetteData {
    pub async fn new(config: AnisetteConfiguration) -> Result<Self, Error> {
        let mut b = AnisetteHeaders::get_anisette_headers_provider(config.clone())?;
        let base_headers = b.provider.get_authentication_headers().await?;
        let user_agent = b.provider.user_agent().map(str::to_owned);

        Ok(AnisetteData {
            base_headers,
            user_agent,
            generated_at: SystemTime::now(),
            config,
        })
    }

    // iphone-control (#453): construct from pre-fetched headers (e.g. an in-memory candidate
    // provisioned during `-29004` recovery before committing `state.plist` to disk).
    pub fn from_parts(
        base_headers: HashMap<String, String>,
        user_agent: Option<String>,
        config: AnisetteConfiguration,
    ) -> Self {
        AnisetteData {
            base_headers,
            user_agent,
            generated_at: SystemTime::now(),
            config,
        }
    }

    // iphone-control (#453): User-Agent for GSA requests (`init`, `complete`, `apptokens`),
    // matching `X-Mme-Client-Info` rather than a hardcoded legacy Darwin/18.7.0 string.
    pub fn gsa_user_agent(&self) -> &str {
        self.user_agent
            .as_deref()
            .unwrap_or(omnisette::adi_proxy::CURRENT_MAC_USER_AGENT)
    }

    pub fn needs_refresh(&self) -> bool {
        // Treat backward clock jumps (NTP/VM resume) as stale so callers refresh instead of panicking.
        match self.generated_at.elapsed() {
            Ok(elapsed) => elapsed.as_secs() > 60,
            Err(_) => true,
        }
    }

    pub fn is_valid(&self) -> bool {
        match self.generated_at.elapsed() {
            Ok(elapsed) => elapsed.as_secs() < 90,
            Err(_) => false,
        }
    }

    pub async fn refresh(&self) -> Result<Self, crate::Error> {
        Self::new(self.config.clone()).await
    }

    pub fn generate_headers(
        &self,
        cpd: bool,
        client_info: bool,
        app_info: bool,
    ) -> Result<HashMap<String, String>, Error> {
        if !self.is_valid() {
            return Err(Error::AnisetteExpired("anisette data expired".into()));
        }

        let mut headers = self.base_headers.clone();
        let old_client_info = headers.remove("X-Mme-Client-Info");

        if client_info {
            let client_info = match old_client_info {
                Some(v) => {
                    let temp = v.as_str();
                    match temp.split('<').nth(3).and_then(|s| s.split('>').next()) {
                        Some(part) => temp.replace(part, "com.apple.AuthKit/1 (com.apple.akd/1.0)"),
                        None => v,
                    }
                }
                None => {
                    return Ok(headers);
                }
            };
            headers.insert("X-Mme-Client-Info".to_owned(), client_info);
        }

        if app_info {
            headers.insert(
                "X-Apple-App-Info".to_owned(),
                omnisette::adi_proxy::GSA_APP_INFO.to_owned(),
            );
            headers.insert(
                "X-Xcode-Version".to_owned(),
                omnisette::adi_proxy::GSA_XCODE_VERSION.to_owned(),
            );
        }

        if cpd {
            // iphone-control (#453): omit X-Apple-I-MD-RINFO from cpd (matching isideload &
            // iPASide 1.2.21) and declare the client app name ("capp": "Xcode") required by
            // Apple's GsService2 init gate since Dec 2026 (fixes -29004 / -20970).
            headers.retain(|k, _| !k.eq_ignore_ascii_case("x-apple-i-md-rinfo"));
            headers.insert("bootstrap".to_owned(), "true".to_owned());
            headers.insert("icscrec".to_owned(), "true".to_owned());
            headers.insert("loc".to_owned(), "en_US".to_owned());
            headers.insert("pbe".to_owned(), "false".to_owned());
            headers.insert("prkgen".to_owned(), "true".to_owned());
            headers.insert("svct".to_owned(), "iCloud".to_owned());
            headers.insert(
                "capp".to_owned(),
                omnisette::adi_proxy::GSA_CLIENT_APP_NAME.to_owned(),
            );
        }

        Ok(headers)
    }

    pub fn to_plist(
        &self,
        cpd: bool,
        client_info: bool,
        app_info: bool,
    ) -> Result<plist::Dictionary, Error> {
        let mut plist = plist::Dictionary::new();
        for (key, value) in self.generate_headers(cpd, client_info, app_info)?.iter() {
            plist.insert(key.to_owned(), plist::Value::String(value.to_owned()));
        }

        Ok(plist)
    }

    pub fn get_header(&self, header: &str) -> Result<String, Error> {
        let headers = self
            .generate_headers(false, true, true)?
            .iter()
            // iphone-control: only the name is case-insensitive. Upstream lowercased the value too, so
            // X-MMe-Client-Info went out as `<mac os x;…>` and Apple's GSA has answered 403 since 2026-11 (#171)
            .map(|(k, v)| (k.to_lowercase(), v.clone()))
            .collect::<HashMap<String, String>>();

        match headers.get(&header.to_lowercase()) {
            Some(v) => Ok(v.to_string()),
            None => Err(Error::DeveloperSessionRequestFailed),
        }
    }
}
