mod login;
mod token;
mod two_factor_auth;

use aes::cipher::BlockModeDecrypt;
use cbc::cipher::{KeyIvInit, block_padding::Pkcs7};
use hmac::{Hmac, KeyInit, Mac};
use reqwest::Response;
use reqwest::header::{HeaderMap, HeaderValue};
use sha2::Sha256;
use srp::ClientVerifier;

use crate::Error;
use crate::auth::anisette_data::AnisetteData;

// iphone-control (#453): shared GrandSlam (`GsService2`) HTTP headers for `init`, `complete`, and
// `apptokens`, matching provisioning's modern Mac UA, serial number, and Xcode app identity
// (fixes SRP -29004 and -20970).
pub(super) fn build_gsa_headers(anisette: &AnisetteData) -> Result<HeaderMap, Error> {
    let mut gsa_headers = HeaderMap::new();
    gsa_headers.insert(
        "Content-Type",
        HeaderValue::from_static("text/x-xml-plist"),
    );
    gsa_headers.insert("Accept", HeaderValue::from_static("text/x-xml-plist"));
    gsa_headers.insert(
        "User-Agent",
        HeaderValue::from_str(anisette.gsa_user_agent())
            .map_err(|e| Error::AnisetteHeaderInvalid(e.to_string()))?,
    );
    gsa_headers.insert(
        "X-MMe-Client-Info",
        HeaderValue::from_str(&anisette.get_header("x-mme-client-info")?)
            .map_err(|e| Error::AnisetteHeaderInvalid(e.to_string()))?,
    );
    gsa_headers.insert(
        "X-Apple-Client-App-Name",
        HeaderValue::from_static(omnisette::adi_proxy::GSA_CLIENT_APP_NAME),
    );
    gsa_headers.insert(
        "X-Apple-I-Client-Bundle-Id",
        HeaderValue::from_static(omnisette::adi_proxy::GSA_CLIENT_BUNDLE_ID),
    );
    gsa_headers.insert(
        "X-Apple-App-Info",
        HeaderValue::from_static(omnisette::adi_proxy::GSA_APP_INFO),
    );
    gsa_headers.insert(
        "X-Xcode-Version",
        HeaderValue::from_static(omnisette::adi_proxy::GSA_XCODE_VERSION),
    );
    let serial = anisette
        .get_header("x-apple-i-srl-no")
        .unwrap_or_else(|_| omnisette::adi_proxy::DEFAULT_MAC_SERIAL.to_owned());
    gsa_headers.insert(
        "X-Apple-I-SRL-NO",
        HeaderValue::from_str(&serial)
            .map_err(|e| Error::AnisetteHeaderInvalid(e.to_string()))?,
    );
    gsa_headers.insert("Connection", HeaderValue::from_static("close"));
    Ok(gsa_headers)
}

pub async fn parse_response(
    res: Result<Response, reqwest::Error>,
) -> Result<plist::Dictionary, Error> {
    let res = res?;
    let status = res.status();
    
    if !status.is_success() {
        return Err(Error::GeneralHttpError {
            url: res.url().to_string(),
            status: status.as_u16(),
            // body: res.text().await?,
        })
    }
    
    let text = res.text().await?;
    let mut res: plist::Dictionary = plist::from_bytes(text.as_bytes())?;
    match res.remove("Response") {
        Some(plist::Value::Dictionary(dict)) => Ok(dict),
        _ => Err(crate::Error::Parse),
    }
}

pub fn check_error(res: &plist::Dictionary) -> Result<(), Error> {
    let res = match res.get("Status") {
        Some(plist::Value::Dictionary(d)) => d,
        _ => res,
    };

    let ec = res
        .get("ec")
        .and_then(|v| v.as_signed_integer())
        .ok_or(Error::Parse)?;
    if ec != 0 {
        let em = res
            .get("em")
            .and_then(|v| v.as_string())
            .unwrap_or_default()
            .to_owned();
        return Err(Error::AuthSrpWithMessage(ec, em));
    }

    Ok(())
}

pub fn decrypt_cbc(usr: &ClientVerifier<Sha256>, data: &[u8]) -> Result<Vec<u8>, Error> {
    let extra_data_key = create_session_key(usr, "extra data key:")?;
    let extra_data_iv = create_session_key(usr, "extra data iv:")?;
    let extra_data_iv = extra_data_iv.get(..16).ok_or(Error::Parse)?;

    cbc::Decryptor::<aes::Aes256>::new_from_slices(&extra_data_key, extra_data_iv)
        .map_err(|_| Error::Parse)?
        .decrypt_padded_vec::<Pkcs7>(data)
        .map_err(|_| Error::Parse)
}

pub fn create_session_key(usr: &ClientVerifier<Sha256>, name: &str) -> Result<Vec<u8>, Error> {
    Ok(Hmac::<Sha256>::new_from_slice(&usr.key())
        .map_err(|_| Error::Parse)?
        .chain_update(name.as_bytes())
        .finalize()
        .into_bytes()
        .to_vec())
}
