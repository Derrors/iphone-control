use std::collections::HashMap;
use std::time::SystemTime;

use omnisette::{AnisetteConfiguration, AnisetteHeaders};

use crate::Error;

#[derive(Debug, Clone)]
pub struct AnisetteData {
    pub base_headers: HashMap<String, String>,
    pub generated_at: SystemTime,
    pub config: AnisetteConfiguration,
}

impl AnisetteData {
    pub async fn new(config: AnisetteConfiguration) -> Result<Self, Error> {
        let mut b = AnisetteHeaders::get_anisette_headers_provider(config.clone())?;
        let base_headers = b.provider.get_authentication_headers().await?;

        Ok(AnisetteData {
            base_headers,
            generated_at: SystemTime::now(),
            config,
        })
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
                "com.apple.gs.xcode.auth".to_owned(),
            );
            headers.insert("X-Xcode-Version".to_owned(), "11.2 (11B41)".to_owned());
        }

        if cpd {
            headers.insert("bootstrap".to_owned(), "true".to_owned());
            headers.insert("icscrec".to_owned(), "true".to_owned());
            headers.insert("loc".to_owned(), "en_GB".to_owned());
            headers.insert("pbe".to_owned(), "false".to_owned());
            headers.insert("prkgen".to_owned(), "true".to_owned());
            headers.insert("svct".to_owned(), "iCloud".to_owned());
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
            .generate_headers(true, true, true)?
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
