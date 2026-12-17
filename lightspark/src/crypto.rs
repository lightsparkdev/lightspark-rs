// Copyright ©, 2023-present, Lightspark Group, Inc. - All Rights Reserved
use std::fmt;

use aes_gcm::aead::consts::U16;
use aes_gcm::aes::Aes256;
use aes_gcm::{aead::Aead, Aes256Gcm, AesGcm, Key, KeyInit};
use base64::{self, DecodeError, Engine};
use cbc::cipher::block_padding::Pkcs7;
use cbc::cipher::{BlockDecryptMut, KeyIvInit};
use pbkdf2::pbkdf2_hmac;
use rand::RngCore;
use rsa::pss::SigningKey;
use rsa::signature::{SignatureEncoding, Signer};
use rsa::{pkcs8::DecodePrivateKey, PrivateKey};
use serde_json::{json, Error, Value};
use sha2::Sha256;

const KEY_LEN: usize = 32;
const IV_LEN: usize = 12;
const SALT_LEN: usize = 16;
const ITERATIONS: u32 = 500000;

#[derive(Debug)]
pub enum CryptoError {
    UnknownVersionError,
    EncryptionError(aes_gcm::Error),
    DecryptionError,
    JSONParsingError(Error),
    ParsingError(DecodeError),
    Secp256k1Error(bitcoin::secp256k1::Error),
    Bip32Error(bitcoin::bip32::Error),
    SigningKeyError,
}

impl fmt::Display for CryptoError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            Self::UnknownVersionError => write!(f, "Unknown version"),
            Self::EncryptionError(err) => write!(f, "Encryption error {}", err),
            Self::DecryptionError => write!(f, "Decryption error"),
            Self::JSONParsingError(err) => write!(f, "JSON Parser error {}", err),
            Self::ParsingError(err) => write!(f, "Graphql Parsing error {}", err),
            Self::Secp256k1Error(err) => write!(f, "Secp256k1 error {}", err),
            Self::Bip32Error(err) => write!(f, "Bip32 error {}", err),
            Self::SigningKeyError => write!(f, "Invalid signing key"),
        }
    }
}

impl std::error::Error for CryptoError {}

fn derive_key(password: &[u8], salt: &[u8], iterations: u32) -> Vec<u8> {
    let mut derived = vec![0u8; KEY_LEN];
    pbkdf2_hmac::<Sha256>(password, salt, iterations, &mut derived);
    derived
}

fn derive_key_iv(
    password: &[u8],
    salt: &[u8],
    iterations: u32,
    length: usize,
) -> (Vec<u8>, Vec<u8>) {
    let mut derived = vec![0u8; length];
    pbkdf2_hmac::<Sha256>(password, salt, iterations, &mut derived);
    let (key, iv) = derived.split_at(KEY_LEN);
    (key.to_vec(), iv.to_vec())
}

pub fn encrypt(plaintext: &[u8], password: &str) -> Result<(String, String), CryptoError> {
    let mut salt = [0u8; SALT_LEN];
    rand::thread_rng().fill_bytes(&mut salt);
    let (key, iv) = derive_key_iv(password.as_bytes(), &salt, ITERATIONS, KEY_LEN + IV_LEN);
    let key: &Key<Aes256Gcm> = key.as_slice().into();

    let cipher = Aes256Gcm::new(key);
    let ciphertext = cipher
        .encrypt(iv.as_slice().into(), plaintext)
        .map_err(CryptoError::EncryptionError)?;
    let header = json!({"v": 4, "i": ITERATIONS});
    Ok((
        header.to_string(),
        base64::engine::general_purpose::STANDARD.encode([&salt[..], &ciphertext[..]].concat()),
    ))
}

type Aes256CbcDec = cbc::Decryptor<Aes256>;

fn decrypt_cbc(ciphertext: &[u8], key: &[u8], iv: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let mut buf = [0u8; 48];
    let pt = Aes256CbcDec::new(key.into(), iv.into())
        .decrypt_padded_b2b_mut::<Pkcs7>(ciphertext, &mut buf)
        .map_err(|_| CryptoError::DecryptionError)?;
    Ok(pt.to_vec())
}

type Aes256Gcm16 = AesGcm<Aes256, U16>;

fn decrypt_gcm(ciphertext: &[u8], key: &[u8], iv: &[u8]) -> Result<Vec<u8>, CryptoError> {
    let key: &Key<Aes256Gcm> = key.into();
    let plaintext = match iv.len() {
        12 => Aes256Gcm::new(key).decrypt(iv.into(), ciphertext),
        16 => Aes256Gcm16::new(key).decrypt(iv.into(), ciphertext),
        _ => return Err(CryptoError::DecryptionError),
    };
    plaintext.map_err(|_| CryptoError::DecryptionError)
}

fn header_iterations(header: &Value) -> Result<u32, CryptoError> {
    header["i"]
        .as_u64()
        .and_then(|i| u32::try_from(i).ok())
        .filter(|&i| i > 0)
        .ok_or(CryptoError::DecryptionError)
}

pub fn decrypt_private_key(
    cipher_version: &str,
    encrypted_value: &str,
    password: &str,
) -> Result<Vec<u8>, CryptoError> {
    let mut decoded = base64::engine::general_purpose::STANDARD
        .decode(encrypted_value)
        .map_err(CryptoError::ParsingError)?;

    let mut header: Value;
    if cipher_version == "AES_256_CBC_PBKDF2_5000_SHA256" {
        header = json!({"v": 0, "i": 5000});
        decoded = decoded
            .get(8..)
            .ok_or(CryptoError::DecryptionError)?
            .to_vec();
    } else {
        header = serde_json::from_str(cipher_version).map_err(CryptoError::JSONParsingError)?;
        if header.get("lsv").unwrap_or(&Value::from(0)) == 2 {
            header["v"] = Value::from(3);
        }
        let v = header["v"].as_i64().unwrap_or(-1);
        if !(0..=4).contains(&v) {
            return Err(CryptoError::UnknownVersionError);
        }
        if v == 3 {
            let iterations = header_iterations(&header)?;
            if decoded.len() < 12 + 8 {
                return Err(CryptoError::DecryptionError);
            }
            let salt_start = decoded.len() - 8;
            let salt = &decoded[salt_start..];
            let nonce = &decoded[..12];
            let ciphertext = &decoded[12..salt_start];
            let key = derive_key(password.as_bytes(), salt, iterations);
            return decrypt_gcm(ciphertext, &key, nonce);
        }
    }
    let v = header["v"].as_i64().unwrap_or(-1);
    let iterations = header_iterations(&header)?;
    let salt_len = if v < 4 { 8 } else { SALT_LEN };
    let iv_len = if v < 4 { 16 } else { IV_LEN };
    if decoded.len() < salt_len {
        return Err(CryptoError::DecryptionError);
    }
    let (salt, ciphertext) = decoded.split_at(salt_len);
    let (key, iv) = derive_key_iv(password.as_bytes(), salt, iterations, KEY_LEN + iv_len);
    if v < 2 {
        decrypt_cbc(ciphertext, &key, &iv)
    } else {
        decrypt_gcm(ciphertext, &key, &iv)
    }
}

pub fn sign_payload(payload: &[u8], signing_key: &[u8]) -> Result<String, CryptoError> {
    let signing_key = if signing_key.first() != Some(&48) {
        base64::engine::general_purpose::STANDARD
            .decode(signing_key)
            .map_err(CryptoError::ParsingError)?
    } else {
        signing_key.to_vec()
    };

    let key = PrivateKey::from_pkcs8_der(&signing_key).map_err(|_| CryptoError::SigningKeyError)?;
    // PSS with SHA-256 and a 32-byte salt. Blinding and the salt use the system RNG.
    let signature = SigningKey::<rsa::sha2::Sha256>::new(key)
        .try_sign(payload)
        .map_err(|_| CryptoError::SigningKeyError)?;

    Ok(json!({
        "v": 1,
        "signature": base64::engine::general_purpose::STANDARD.encode(signature.to_bytes()),
    })
    .to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decrypts_v2_gcm_with_a_16_byte_iv() {
        let plaintext = decrypt_private_key(
            r#"{"v": 2, "i": 1000}"#,
            "AQIDBAUGBwiJX2NuLBmb6Utx52pvLQuSk17B8q8vGSKH2kntjA==",
            "password",
        )
        .unwrap();
        assert_eq!(plaintext, b"v2 secret key");
    }

    #[test]
    fn malformed_input_returns_an_error() {
        let short = base64::engine::general_purpose::STANDARD.encode([0u8; 4]);
        let full = base64::engine::general_purpose::STANDARD.encode([0u8; 64]);
        for (header, value) in [
            ("AES_256_CBC_PBKDF2_5000_SHA256", short.as_str()),
            (r#"{"v": 3, "i": 1000}"#, short.as_str()),
            (r#"{"v": 1, "lsv": 2, "i": 1000}"#, short.as_str()),
            (r#"{"v": 4, "i": 1000}"#, short.as_str()),
            (r#"{"v": 4, "i": -1}"#, full.as_str()),
            (r#"{"v": 4, "i": 4294967296}"#, full.as_str()),
            (r#"{"v": 4}"#, full.as_str()),
        ] {
            assert!(
                decrypt_private_key(header, value, "password").is_err(),
                "{header}"
            );
        }
    }

    // 2048-bit RSA test key, PKCS#8 DER in base64. Used only by these tests.
    const TEST_RSA_KEY: &str = concat!(
        "MIIEvAIBADANBgkqhkiG9w0BAQEFAASCBKYwggSiAgEAAoIBAQDGcFCEdKgCbqn3N7lsQ4RsRWSt",
        "/mokvCfuDjd1d5Heg773S2UHK3EfF5QRvY08DoP1sxZPtAoZSVUFRLeHbommQQ8wzp30hArtDtS+",
        "XLbSqsIQRlbFm6WghomyrrerYnwNI5gs8lXpvFf2sOUwtKGEJGIlRWckK1TjdBZPPdRgDy9tR1Ar",
        "sB7uSfqQ/cMCDNiUtQgk7xAFd4YgYUHA0SaPdA14NB4zbBgvtgp/zBehTsYiz8szWfq0X/RNjktU",
        "iUgIknWVNOaJgOcUmnL186D7CPiJVfX5w2LT2whh5FuGuSocYO83N575KhcQ6sRAgD6tJJHsCPXY",
        "bwMuN1yPRmOlAgMBAAECggEAY9RZDWnKo/6cTxyfkdGdqwJ2Ffpp17U4uVA5okTXA4Rv6+ToHGVE",
        "cYnhGdOsW8xJoq/Hx60hb3su5ImfcuivIw6T38/yMvLCtGPDr0jhSLZTDvDz8lHNTyaf215+VCAl",
        "nE6N3f7ELeRstFRl2MzmfJ35KhryOoX6HLtoBdFrKC9X6ghu8wCuZgSv7VgDRpXswbnljqO5kV0M",
        "6ttlMW8BCCDa0q3PU85N0/EPEUaqX0ySvI/xjkFOQstBysHxDLmuwy2Yr9TiUCAGUhqa7xMYc5WD",
        "gGcgb0wMQ8ul2pC938vc190HCfQh2rBL2xUMc43zjhdOMdAW6aqoB4/QYesTQQKBgQD1XCbYUawG",
        "4n8T2gFz+YEZb12lFmehAPEjEMMqMa0RZ4awC/h5jm7j5YrBNpf4uaJKAvrYTfyJKRHPesgZ673B",
        "D9BSkBh48frTkUC52N6KvUOTxjM3qMMYq5ca1hOrx4N1rLbinX3SpOpZb4iHdm/qfryUweHBsoMh",
        "6w0dyyKU2QKBgQDPC0UENaQ8hNW1xCufIPLVxlQFzKDednlTHPhk81mL2lgHMT92mmqgVykC262A",
        "Dm1vjWasr8ROLujrZV9gDdmVz55Xxv9PQWFYlhZNb6a5Wv9XJMteh1GatXVIXBLWeQUABO6+YzGD",
        "yRcMwcFXon347lNlF+dvVQJuSC6j8QIVrQKBgFYyubLlfnosuFhRDpGf5ir5ZPzKkj2OByk6ilYY",
        "faTPqhHPIswRrgOCcOzQMTPAg7NcuKOlQkMtmoQ5rnLszw00cQuQdAiJeoU5UnP4LLaxJzyTNQso",
        "zuGr5roW23JN9XEx7E5Q5hNKvMoO1PhCM68+NyJLuvRBsrAH0+PTqaKBAoGAIsK2nKVQ5KQ8qR69",
        "YCMNAh0hIDQh0he7+NtFTNWadCN9Yf+/su7r9e2MQiGVuIkzkGYCFf4QjDvN+S902tCYdlF8OSp8",
        "1NaaPGA+cFPNfxMrCXtw9XbsmXfbsAFdXErHLyCk4KwQtRp+1zJ0fn0Wf0OsFq3zujpghRlzUyz0",
        "d6UCgYBU6zNIccmFOdvcMu9Ga5fBm9qjOEK61nHpGHLmxjfKwcZGZMPIUnWiRps65KK9fBG8v5MY",
        "zDnoNqwoIQQRn9QCB48RE6RX5gathtO5IB65ujxhZ59epQ46tzQDB0OZ+4jSnkC/rQXgAvJTzF0S",
        "VLwD1syDGIZrCV7ptFTfLdq5fg==",
    );

    #[test]
    fn signs_with_rsa_pss_sha256_and_a_32_byte_salt() {
        use rsa::pss::{Signature, VerifyingKey};
        use rsa::signature::Verifier;

        let key_der = base64::engine::general_purpose::STANDARD
            .decode(TEST_RSA_KEY)
            .unwrap();
        let public_key = PrivateKey::from_pkcs8_der(&key_der)
            .unwrap()
            .to_public_key();
        // Checks the salt length too: it must be the SHA-256 output size.
        let verifying_key = VerifyingKey::<rsa::sha2::Sha256>::new(public_key);

        // The key can be raw DER or base64 DER.
        for key in [key_der.as_slice(), TEST_RSA_KEY.as_bytes()] {
            let output: Value =
                serde_json::from_str(&sign_payload(b"payload", key).unwrap()).unwrap();
            assert_eq!(output["v"], 1);
            let signature = base64::engine::general_purpose::STANDARD
                .decode(output["signature"].as_str().unwrap())
                .unwrap();
            assert_eq!(signature.len(), 256);
            let signature = Signature::try_from(signature.as_slice()).unwrap();
            assert!(verifying_key.verify(b"payload", &signature).is_ok());
            assert!(verifying_key.verify(b"other payload", &signature).is_err());
        }
    }

    #[test]
    fn invalid_signing_key_returns_an_error() {
        assert!(matches!(
            sign_payload(b"payload", b""),
            Err(CryptoError::SigningKeyError)
        ));
        assert!(matches!(
            sign_payload(b"payload", &[48, 1, 2, 3]),
            Err(CryptoError::SigningKeyError)
        ));
    }
}
