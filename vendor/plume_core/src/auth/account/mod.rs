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
