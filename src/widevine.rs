use std::{
    fs,
    path::Path,
    time::{SystemTime, UNIX_EPOCH},
};

use aes::Aes128;
use cbc::cipher::{block_padding::Pkcs7, BlockDecryptMut, KeyIvInit};
use cmac::Cmac;
use hmac::{Hmac, Mac};
use prost::Message;
use rand::RngCore;
use rsa::{
    pkcs1::DecodeRsaPrivateKey, pkcs8::DecodePrivateKey, pss::Pss, Oaep, RsaPrivateKey,
    RsaPublicKey,
};
use sha1::Sha1;
use sha2::Digest;
use sha2::Sha256;

use crate::{
    config::Config,
    error::{CrdlError, Result},
};

type HmacSha256 = Hmac<Sha256>;
type Aes128CbcDec = cbc::Decryptor<Aes128>;

/// Widevine system ID as UUID text.
pub const WIDEVINE_SYSTEM_ID_UUID: &str = "edef8ba9-79d6-4ace-a3c8-27dcd51d21ed";

// ---------------------------------------------------------------------------
// Protobuf definitions (handwritten, only the required fields)
// ---------------------------------------------------------------------------

#[derive(Clone, PartialEq, Message)]
pub struct ClientIdentification {
    #[prost(int32, optional, tag = "1")]
    pub r#type: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub token: Option<Vec<u8>>,
    #[prost(message, repeated, tag = "3")]
    pub client_info: Vec<NameValue>,
    #[prost(bytes = "vec", optional, tag = "4")]
    pub provider_client_token: Option<Vec<u8>>,
    #[prost(uint32, optional, tag = "5")]
    pub license_counter: Option<u32>,
    #[prost(bytes = "vec", optional, tag = "6")]
    pub client_capabilities: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "7")]
    pub vmp_data: Option<Vec<u8>>,
    #[prost(bytes = "vec", repeated, tag = "8")]
    pub device_credentials: Vec<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct NameValue {
    #[prost(string, optional, tag = "1")]
    pub name: Option<String>,
    #[prost(string, optional, tag = "2")]
    pub value: Option<String>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LicenseRequest {
    /// Serialized `ClientIdentification`.
    #[prost(bytes = "vec", optional, tag = "1")]
    pub client_id: Option<Vec<u8>>,
    #[prost(message, optional, tag = "2")]
    pub content_id: Option<ContentIdentification>,
    #[prost(int32, optional, tag = "3")]
    pub r#type: Option<i32>,
    #[prost(int64, optional, tag = "4")]
    pub request_time: Option<i64>,
    #[prost(int32, optional, tag = "6")]
    pub protocol_version: Option<i32>,
    #[prost(uint32, optional, tag = "7")]
    pub key_control_nonce: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct ContentIdentification {
    #[prost(message, optional, tag = "1")]
    pub widevine_pssh_data: Option<WidevinePsshData>,
}

#[derive(Clone, PartialEq, Message)]
pub struct WidevinePsshData {
    #[prost(bytes = "vec", repeated, tag = "1")]
    pub pssh_data: Vec<Vec<u8>>,
    #[prost(int32, optional, tag = "2")]
    pub license_type: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub request_id: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct SignedMessage {
    #[prost(int32, optional, tag = "1")]
    pub r#type: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub msg: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub signature: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "4")]
    pub session_key: Option<Vec<u8>>,
    #[prost(int32, optional, tag = "8")]
    pub session_key_type: Option<i32>,
    #[prost(bytes = "vec", optional, tag = "9")]
    pub oemcrypto_core_message: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct License {
    #[prost(message, optional, tag = "1")]
    pub id: Option<LicenseIdentification>,
    #[prost(message, repeated, tag = "3")]
    pub key: Vec<KeyContainer>,
    #[prost(uint32, optional, tag = "7")]
    pub protection_scheme: Option<u32>,
}

#[derive(Clone, PartialEq, Message)]
pub struct LicenseIdentification {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub request_id: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub session_id: Option<Vec<u8>>,
}

#[derive(Clone, PartialEq, Message)]
pub struct KeyContainer {
    #[prost(bytes = "vec", optional, tag = "1")]
    pub id: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "2")]
    pub iv: Option<Vec<u8>>,
    #[prost(bytes = "vec", optional, tag = "3")]
    pub key: Option<Vec<u8>>,
    #[prost(int32, optional, tag = "4")]
    pub r#type: Option<i32>,
}

// ---------------------------------------------------------------------------
// Device / WVD
// ---------------------------------------------------------------------------

/// Widevine device: client ID, private RSA key and optional VMP block.
#[derive(Clone)]
pub struct Device {
    pub client_id_bytes: Vec<u8>,
    pub private_key: RsaPrivateKey,
    pub device_type: u8,
    pub security_level: u8,
}

impl std::fmt::Debug for Device {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Device")
            .field("client_id_bytes_len", &self.client_id_bytes.len())
            .field("device_type", &self.device_type)
            .field("security_level", &self.security_level)
            .finish_non_exhaustive()
    }
}

impl Device {
    pub fn public_key(&self) -> RsaPublicKey {
        RsaPublicKey::from(&self.private_key)
    }

    pub fn client_id(&self) -> Result<ClientIdentification> {
        ClientIdentification::decode(self.client_id_bytes.as_slice())
            .map_err(|e| CrdlError::Widevine(format!("Client ID is not valid protobuf: {e}")))
    }
}

/// Loads the device from `Config`: prefers `.wvd`, else `client_id` + `private_key`.
pub fn load_device(config: &Config) -> Result<Device> {
    let wvd = config.wvd_path();
    let client_id = config.client_id_path();
    let private_key = config.private_key_path();

    match (wvd, client_id, private_key) {
        (Some(path), _, _) => from_wvd_path(&path),
        (None, Some(cid), Some(key)) => from_raw_paths(&cid, &key),
        (None, Some(_), None) => Err(CrdlError::Widevine(
            "Widevine: --client-id given, but --private-key is missing".into(),
        )),
        (None, None, Some(_)) => Err(CrdlError::Widevine(
            "Widevine: --private-key given, but --client-id is missing".into(),
        )),
        (None, None, None) => Err(CrdlError::Widevine(
            "No Widevine device file configured. Use --wvd <device.wvd> or \
             --client-id <client_id.bin> --private-key <private_key.pem> (or the \
             corresponding fields in ~/.config/crdl-rs/config.toml)."
                .into(),
        )),
    }
}

pub fn from_wvd_path(path: &Path) -> Result<Device> {
    let bytes = fs::read(path).map_err(|e| {
        CrdlError::Widevine(format!("Could not read WVD file {}: {e}", path.display()))
    })?;
    parse_wvd(&bytes)
        .map_err(|e| CrdlError::Widevine(format!("WVD file {} is invalid: {e}", path.display())))
}

pub fn from_raw_paths(client_id_path: &Path, private_key_path: &Path) -> Result<Device> {
    let client_id = fs::read(client_id_path).map_err(|e| {
        CrdlError::Widevine(format!(
            "Could not read client ID file {}: {e}",
            client_id_path.display()
        ))
    })?;
    let key_bytes = fs::read(private_key_path).map_err(|e| {
        CrdlError::Widevine(format!(
            "Could not read private key file {}: {e}",
            private_key_path.display()
        ))
    })?;
    from_raw(&client_id, &key_bytes)
}

/// Creates a device from raw `ClientIdentification` protobuf and a PEM/DER key.
pub fn from_raw(client_id: &[u8], private_key: &[u8]) -> Result<Device> {
    if client_id.is_empty() {
        return Err(CrdlError::Widevine("Client ID file is empty".into()));
    }
    let client = ClientIdentification::decode(client_id).map_err(|e| {
        CrdlError::Widevine(format!(
            "client_id.bin is not a valid ClientIdentification protobuf: {e}"
        ))
    })?;
    if client.token.as_ref().map(|t| t.is_empty()).unwrap_or(true) {
        // Not strictly required for the challenge, but a good hint that the
        // wrong file was given.
        return Err(CrdlError::Widevine(
            "client_id.bin contains no token (DRM certificate). Wrong file?".into(),
        ));
    }
    let key = parse_private_key(private_key)?;
    Ok(Device {
        client_id_bytes: client_id.to_vec(),
        private_key: key,
        device_type: 1,
        security_level: 3,
    })
}

/// Parses a `.wvd` file (version 1 and 2). For version 1 the VMP block is
/// copied into `ClientIdentification.vmp_data` unless a VMP block is
/// already present there.
pub fn parse_wvd(data: &[u8]) -> std::result::Result<Device, String> {
    if data.len() < 7 {
        return Err("file is too short for a WVD header".into());
    }
    if &data[0..3] != b"WVD" {
        return Err("missing WVD signature (magic 'WVD')".into());
    }
    let version = data[3];
    let device_type = data[4];
    let security_level = data[5];
    // data[6] = flags (currently always 0)
    let body = &data[7..];

    let mut cursor = 0usize;
    let key_len = read_u16_be(body, &mut cursor)? as usize;
    let key_bytes = take(body, &mut cursor, key_len, "private key")?;
    let client_len = read_u16_be(body, &mut cursor)? as usize;
    let client_bytes = take(body, &mut cursor, client_len, "client ID")?;
    if client_len == 0 {
        return Err("client ID is empty".into());
    }
    let vmp_bytes = match version {
        1 => {
            let vmp_len = read_u16_be(body, &mut cursor)? as usize;
            let vmp = take(body, &mut cursor, vmp_len, "VMP")?;
            if vmp.is_empty() {
                None
            } else {
                Some(vmp.to_vec())
            }
        }
        2 => None,
        other => return Err(format!("unsupported WVD version {other}")),
    };
    if cursor != body.len() {
        return Err(format!(
            "WVD contains {} unexpected trailing bytes",
            body.len() - cursor
        ));
    }

    let private_key = parse_private_key(key_bytes).map_err(|e| e.to_string())?;
    let mut client_id_bytes = client_bytes.to_vec();
    if let Some(vmp) = vmp_bytes {
        let mut client = ClientIdentification::decode(client_bytes)
            .map_err(|e| format!("client ID is not valid protobuf: {e}"))?;
        if client
            .vmp_data
            .as_ref()
            .map(|v| v.is_empty())
            .unwrap_or(true)
        {
            client.vmp_data = Some(vmp);
            client_id_bytes = client.encode_to_vec();
        }
    } else {
        ClientIdentification::decode(client_bytes)
            .map_err(|e| format!("client ID is not valid protobuf: {e}"))?;
    }

    Ok(Device {
        client_id_bytes,
        private_key,
        device_type,
        security_level,
    })
}

fn read_u16_be(body: &[u8], cursor: &mut usize) -> std::result::Result<u16, String> {
    if *cursor + 2 > body.len() {
        return Err("unexpected end of file in length field".into());
    }
    let value = u16::from_be_bytes([body[*cursor], body[*cursor + 1]]);
    *cursor += 2;
    Ok(value)
}

fn take<'a>(
    body: &'a [u8],
    cursor: &mut usize,
    len: usize,
    label: &str,
) -> std::result::Result<&'a [u8], String> {
    let end = cursor
        .checked_add(len)
        .ok_or_else(|| format!("length overflow in {label} field"))?;
    if end > body.len() {
        return Err(format!(
            "{label} field needs {len} bytes, only {} available",
            body.len() - *cursor
        ));
    }
    let slice = &body[*cursor..end];
    *cursor = end;
    Ok(slice)
}

pub fn parse_private_key(data: &[u8]) -> Result<RsaPrivateKey> {
    let text = std::str::from_utf8(data).ok();
    let key = if let Some(text) = text.filter(|t| t.contains("-----BEGIN")) {
        RsaPrivateKey::from_pkcs8_pem(text)
            .or_else(|_| RsaPrivateKey::from_pkcs1_pem(text))
            .map_err(|e| {
                CrdlError::Widevine(format!(
                    "Could not read private key as PEM (PKCS#8/PKCS#1): {e}"
                ))
            })?
    } else {
        RsaPrivateKey::from_pkcs8_der(data)
            .or_else(|_| RsaPrivateKey::from_pkcs1_der(data))
            .map_err(|e| {
                CrdlError::Widevine(format!(
                    "Could not read private key as DER (PKCS#8/PKCS#1): {e}"
                ))
            })?
    };
    key.validate()
        .map_err(|e| CrdlError::Widevine(format!("RSA private key is invalid: {e}")))?;
    Ok(key)
}

/// Serializes a WVD v2 file (for tests/tools).
pub fn encode_wvd_v2(
    device_type: u8,
    security_level: u8,
    private_key_der: &[u8],
    client_id: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    out.extend_from_slice(b"WVD");
    out.push(2);
    out.push(device_type);
    out.push(security_level);
    out.push(0);
    out.extend_from_slice(&(private_key_der.len() as u16).to_be_bytes());
    out.extend_from_slice(private_key_der);
    out.extend_from_slice(&(client_id.len() as u16).to_be_bytes());
    out.extend_from_slice(client_id);
    out
}

// ---------------------------------------------------------------------------
// Challenge / license
// ---------------------------------------------------------------------------

/// Contents of the license request needed to verify the response and
/// derive its keys.
#[derive(Clone)]
pub struct ChallengeContext {
    pub request_bytes: Vec<u8>,
    pub request_id: Vec<u8>,
}

/// Result of a license request: all decrypted content keys.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContentKey {
    pub kid: [u8; 16],
    pub key: [u8; 16],
    /// Widevine KeyType: 2 = CONTENT.
    pub key_type: i32,
}

impl Device {
    /// Builds a signed `SignedMessage(LICENSE_REQUEST)` for the raw PSSH box
    /// payload (WidevinePsshData or the box data directly).
    pub fn challenge(&self, pssh_payload: &[u8]) -> Result<(Vec<u8>, ChallengeContext)> {
        self.challenge_with(
            pssh_payload,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .map(|d| d.as_secs() as i64)
                .unwrap_or(0),
        )
    }

    pub fn challenge_with(
        &self,
        pssh_payload: &[u8],
        request_time: i64,
    ) -> Result<(Vec<u8>, ChallengeContext)> {
        if pssh_payload.is_empty() {
            return Err(CrdlError::Widevine(
                "PSSH payload is empty; manifest contains no Widevine initialization".into(),
            ));
        }
        let mut rng = rand::rngs::OsRng;
        let mut request_id = vec![0u8; 16];
        rng.fill_bytes(&mut request_id);
        let key_control_nonce = loop {
            let n = rng.next_u32();
            if n != 0 {
                break n;
            }
        };
        let request = LicenseRequest {
            client_id: Some(self.client_id_bytes.clone()),
            content_id: Some(ContentIdentification {
                widevine_pssh_data: Some(WidevinePsshData {
                    pssh_data: vec![pssh_payload.to_vec()],
                    // AUTOMATIC = 0
                    license_type: Some(0),
                    request_id: Some(request_id.clone()),
                }),
            }),
            // NEW = 1
            r#type: Some(1),
            request_time: Some(request_time),
            // VERSION_2_1 = 21
            protocol_version: Some(21),
            key_control_nonce: Some(key_control_nonce),
        };
        let request_bytes = request.encode_to_vec();

        // RSASSA-PSS with SHA-1 and salt length 20 (signature over the SHA1 hash).
        let digest = Sha1::digest(&request_bytes);
        let signature = self
            .private_key
            .sign_with_rng(&mut rng, Pss::new_with_salt::<Sha1>(20), &digest)
            .map_err(|e| CrdlError::Widevine(format!("Could not sign challenge: {e}")))?;

        let signed = SignedMessage {
            // LICENSE_REQUEST = 1
            r#type: Some(1),
            msg: Some(request_bytes.clone()),
            signature: Some(signature),
            session_key: None,
            session_key_type: None,
            oemcrypto_core_message: None,
        };
        Ok((
            signed.encode_to_vec(),
            ChallengeContext {
                request_bytes,
                request_id,
            },
        ))
    }

    /// Parses and verifies the license response and decrypts the content
    /// keys.
    pub fn parse_license(
        &self,
        context: &ChallengeContext,
        license_bytes: &[u8],
    ) -> Result<Vec<ContentKey>> {
        if license_bytes.is_empty() {
            return Err(CrdlError::Widevine("License response is empty".into()));
        }
        let signed = SignedMessage::decode(license_bytes).map_err(|e| {
            CrdlError::Widevine(format!(
                "License response is not a valid SignedMessage protobuf: {e}"
            ))
        })?;
        if signed.r#type != Some(2) {
            let kind = match signed.r#type {
                Some(3) => "ERROR_RESPONSE".to_string(),
                Some(t) => t.to_string(),
                None => "unknown".to_string(),
            };
            let detail = signed
                .msg
                .as_deref()
                .map(|m| {
                    String::from_utf8_lossy(m)
                        .trim()
                        .chars()
                        .take(200)
                        .collect::<String>()
                })
                .unwrap_or_default();
            return Err(CrdlError::Widevine(format!(
                "License response is not a LICENSE message (type {kind}){}",
                if detail.is_empty() {
                    String::new()
                } else {
                    format!(": {detail}")
                }
            )));
        }
        let encrypted_session_key = signed.session_key.as_deref().ok_or_else(|| {
            CrdlError::Widevine("License response contains no session_key".into())
        })?;
        let session_key = self
            .private_key
            .decrypt(Oaep::new::<Sha1>(), encrypted_session_key)
            .map_err(|e| {
                CrdlError::Widevine(format!(
                    "Could not decrypt session_key with the device key: {e}"
                ))
            })?;
        if session_key.len() != 16 {
            return Err(CrdlError::Widevine(format!(
                "session_key has {} bytes instead of 16",
                session_key.len()
            )));
        }

        // Key derivation according to the Widevine License Protocol:
        // enc_key = CMAC(session_key, 0x01 || "ENCRYPTION\0" || request || u32be(128))
        // mac_key_server = CMAC(..., 0x01 || "AUTHENTICATION\0" || request || u32be(512))
        //                 || CMAC(..., 0x02 || "AUTHENTICATION\0" || request || u32be(512))
        let enc_key = derive_context_cmac(
            &session_key,
            b"ENCRYPTION\0",
            &context.request_bytes,
            1,
            128,
        )?;
        let mac1 = derive_context_cmac(
            &session_key,
            b"AUTHENTICATION\0",
            &context.request_bytes,
            1,
            512,
        )?;
        let mac2 = derive_context_cmac(
            &session_key,
            b"AUTHENTICATION\0",
            &context.request_bytes,
            2,
            512,
        )?;
        let mut mac_key_server = mac1.to_vec();
        mac_key_server.extend_from_slice(&mac2);

        let msg = signed.msg.as_deref().unwrap_or(&[]);
        let mut hmac = HmacSha256::new_from_slice(&mac_key_server)
            .map_err(|e| CrdlError::Widevine(format!("HMAC initialization failed: {e}")))?;
        if let Some(prefix) = signed.oemcrypto_core_message.as_deref() {
            hmac.update(prefix);
        }
        hmac.update(msg);
        let provided_sig = signed
            .signature
            .as_deref()
            .ok_or_else(|| CrdlError::Widevine("License response contains no signature".into()))?;
        hmac.verify_slice(provided_sig).map_err(|_| {
            CrdlError::Widevine(
                "HMAC signature of the license response is invalid (wrong session_key or tampered response)"
                    .into(),
            )
        })?;

        let license = License::decode(msg).map_err(|e| {
            CrdlError::Widevine(format!("License message is not valid protobuf: {e}"))
        })?;

        let response_request_id = license.id.as_ref().and_then(|id| id.request_id.as_deref());
        if let Some(returned) = response_request_id {
            if !context.request_id.is_empty() && returned != context.request_id.as_slice() {
                return Err(CrdlError::Widevine(
                    "License response belongs to a different request_id".into(),
                ));
            }
        }

        let mut keys = Vec::new();
        for container in &license.key {
            let key_type = container.r#type.unwrap_or(2);
            let raw_key = container
                .key
                .as_deref()
                .ok_or_else(|| CrdlError::Widevine("KeyContainer contains no key".into()))?;
            let iv = container.iv.as_deref().unwrap_or(&[]);
            if iv.len() != 16 {
                return Err(CrdlError::Widevine(format!(
                    "KeyContainer IV has {} bytes instead of 16",
                    iv.len()
                )));
            }
            if raw_key.is_empty() || raw_key.len() % 16 != 0 {
                return Err(CrdlError::Widevine(format!(
                    "Encrypted key has invalid length {}",
                    raw_key.len()
                )));
            }
            let cipher = Aes128CbcDec::new_from_slices(&enc_key, iv)
                .map_err(|e| CrdlError::Widevine(format!("AES-CBC initialization failed: {e}")))?;
            let mut buf = raw_key.to_vec();
            let decrypted = cipher.decrypt_padded_mut::<Pkcs7>(&mut buf).map_err(|_| {
                CrdlError::Widevine("Could not decrypt KeyContainer with AES-128-CBC/PKCS7".into())
            })?;
            if decrypted.len() != 16 {
                return Err(CrdlError::Widevine(format!(
                    "Decrypted content key has {} bytes instead of 16",
                    decrypted.len()
                )));
            }
            let mut key = [0u8; 16];
            key.copy_from_slice(decrypted);
            let kid_bytes = container.id.as_deref().unwrap_or(&[]);
            let mut kid = [0u8; 16];
            if kid_bytes.len() == 16 {
                kid.copy_from_slice(kid_bytes);
            } else if !kid_bytes.is_empty() {
                let len = kid_bytes.len().min(16);
                kid[..len].copy_from_slice(&kid_bytes[..len]);
            }
            keys.push(ContentKey { kid, key, key_type });
        }
        if keys.is_empty() {
            return Err(CrdlError::Widevine(
                "License response contains no keys".into(),
            ));
        }
        Ok(keys)
    }
}

fn derive_context_cmac(
    session_key: &[u8],
    label: &[u8],
    request: &[u8],
    counter: u8,
    key_bits: u32,
) -> Result<[u8; 16]> {
    let mut cmac = Cmac::<Aes128>::new_from_slice(session_key)
        .map_err(|e| CrdlError::Widevine(format!("CMAC initialization failed: {e}")))?;
    cmac.update(&[counter]);
    cmac.update(label);
    cmac.update(request);
    cmac.update(&key_bits.to_be_bytes());
    let tag = cmac.finalize().into_bytes();
    let mut out = [0u8; 16];
    out.copy_from_slice(&tag);
    Ok(out)
}

/// Selects the content key matching the KID from the license keys.
pub fn select_key_for_kid<'a>(keys: &'a [ContentKey], kid: &[u8; 16]) -> Option<&'a ContentKey> {
    keys.iter()
        .find(|k| k.key_type == 2 && &k.kid == kid)
        .or_else(|| keys.iter().find(|k| &k.kid == kid))
}

/// Filters out all content keys (type 2).
pub fn content_keys(keys: &[ContentKey]) -> Vec<ContentKey> {
    keys.iter().filter(|k| k.key_type == 2).cloned().collect()
}

/// Converts the license keys into `(kid_hex, key_hex)` pairs for FFmpeg.
pub fn keys_as_hex_pairs(keys: &[ContentKey]) -> Vec<(String, String)> {
    keys.iter()
        .filter(|k| k.key_type == 2 || k.key_type == 0)
        .map(|k| (hex::encode(k.kid), hex::encode(k.key)))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use aes::cipher::BlockEncryptMut;
    use rand::rngs::OsRng;
    use rsa::pkcs8::EncodePrivateKey;
    use rsa::traits::PublicKeyParts;

    fn test_device() -> (Device, RsaPrivateKey) {
        let mut rng = OsRng;
        let key = RsaPrivateKey::new(&mut rng, 2048).unwrap();
        let client = ClientIdentification {
            r#type: Some(1),
            token: Some(b"fake-cert-token".to_vec()),
            client_info: vec![NameValue {
                name: Some("company_name".into()),
                value: Some("Crunchyroll".into()),
            }],
            provider_client_token: None,
            license_counter: Some(1),
            client_capabilities: Some(vec![0x08, 0x01]),
            vmp_data: None,
            device_credentials: vec![],
        };
        let device = Device {
            client_id_bytes: client.encode_to_vec(),
            private_key: key.clone(),
            device_type: 1,
            security_level: 3,
        };
        (device, key)
    }

    fn build_mock_license(
        public_key: &RsaPublicKey,
        request_bytes: &[u8],
        request_id: &[u8],
        session_key: &[u8; 16],
        entries: &[(&[u8; 16], &[u8; 16])],
    ) -> Vec<u8> {
        let enc_key =
            derive_context_cmac(session_key, b"ENCRYPTION\0", request_bytes, 1, 128).unwrap();
        let mac1 =
            derive_context_cmac(session_key, b"AUTHENTICATION\0", request_bytes, 1, 512).unwrap();
        let mac2 =
            derive_context_cmac(session_key, b"AUTHENTICATION\0", request_bytes, 2, 512).unwrap();
        let mut mac_key = mac1.to_vec();
        mac_key.extend_from_slice(&mac2);

        let mut containers = Vec::new();
        for (kid, key) in entries {
            let iv = [0x11u8; 16];
            let cipher = cbc::Encryptor::<Aes128>::new_from_slices(&enc_key, &iv).unwrap();
            let buf = key.to_vec();
            let ct = cipher.encrypt_padded_vec_mut::<Pkcs7>(&buf);
            containers.push(KeyContainer {
                id: Some(kid.to_vec()),
                iv: Some(iv.to_vec()),
                key: Some(ct),
                r#type: Some(2),
            });
        }
        let license = License {
            id: Some(LicenseIdentification {
                request_id: Some(request_id.to_vec()),
                session_id: Some(vec![1, 2, 3, 4]),
            }),
            key: containers,
            protection_scheme: None,
        };
        let msg = license.encode_to_vec();
        let mut mac = HmacSha256::new_from_slice(&mac_key).unwrap();
        mac.update(&msg);
        let sig = mac.finalize().into_bytes().to_vec();
        let mut rng = OsRng;
        let encrypted_session_key = public_key
            .encrypt(&mut rng, Oaep::new::<Sha1>(), session_key)
            .unwrap();
        let signed = SignedMessage {
            r#type: Some(2),
            msg: Some(msg),
            signature: Some(sig),
            session_key: Some(encrypted_session_key),
            session_key_type: Some(1),
            oemcrypto_core_message: None,
        };
        signed.encode_to_vec()
    }

    #[test]
    fn challenge_is_signed_and_contains_client_and_pssh() {
        let (device, key) = test_device();
        let pssh = b"raw-widevine-pssh-payload";
        let (challenge, ctx) = device.challenge_with(pssh, 1_700_000_000).unwrap();
        let signed = SignedMessage::decode(challenge.as_slice()).unwrap();
        assert_eq!(signed.r#type, Some(1));
        let req = LicenseRequest::decode(signed.msg.as_deref().unwrap()).unwrap();
        assert_eq!(req.r#type, Some(1));
        assert_eq!(req.protocol_version, Some(21));
        assert_eq!(req.request_time, Some(1_700_000_000));
        assert!(req.key_control_nonce.unwrap() != 0);
        assert_eq!(
            req.client_id.as_deref(),
            Some(device.client_id_bytes.as_slice())
        );
        let request_bytes = req.encode_to_vec();
        let content = req
            .content_id
            .as_ref()
            .unwrap()
            .widevine_pssh_data
            .as_ref()
            .unwrap();
        assert_eq!(content.pssh_data, vec![pssh.to_vec()]);
        assert_eq!(content.license_type, Some(0));
        assert_eq!(
            content.request_id.as_deref(),
            Some(ctx.request_id.as_slice())
        );

        // Verify the signature with the public key (PSS, SHA1, salt 20).
        let digest = Sha1::digest(&request_bytes);
        let pubkey = RsaPublicKey::from(&key);
        let pss = rsa::pss::VerifyingKey::<Sha1>::new_with_salt_len(pubkey, 20);
        let sig = signed.signature.unwrap();
        // `Verifier::verify` hashes the message itself, so pass the raw bytes.
        use rsa::signature::Verifier;
        pss.verify(
            &request_bytes,
            &rsa::pss::Signature::try_from(sig.as_slice()).unwrap(),
        )
        .unwrap();
        let _ = digest;
    }

    #[test]
    fn parses_mock_license_and_verifies_hmac() {
        let (device, key) = test_device();
        let (_, ctx) = device.challenge_with(b"pssh", 1).unwrap();
        let kid1 = [0xAAu8; 16];
        let key1 = [0x01u8; 16];
        let kid2 = [0xBBu8; 16];
        let key2 = [0x02u8; 16];
        let session = [0x42u8; 16];
        let license = build_mock_license(
            &device.public_key(),
            &ctx.request_bytes,
            &ctx.request_id,
            &session,
            &[(&kid1, &key1), (&kid2, &key2)],
        );
        let keys = device.parse_license(&ctx, &license).unwrap();
        assert_eq!(keys.len(), 2);
        assert_eq!(keys[0].kid, kid1);
        assert_eq!(keys[0].key, key1);
        assert_eq!(keys[1].kid, kid2);
        assert_eq!(keys[1].key, key2);
        assert_eq!(select_key_for_kid(&keys, &kid2).unwrap().key, key2);

        // A tampered signature is rejected.
        let mut tampered = SignedMessage::decode(license.as_slice()).unwrap();
        let mut sig = tampered.signature.clone().unwrap();
        sig[0] ^= 0xFF;
        tampered.signature = Some(sig);
        let err = device
            .parse_license(&ctx, &tampered.encode_to_vec())
            .unwrap_err();
        assert!(err.to_string().contains("HMAC"), "{err}");
        let _ = (&key, key.n().bits());
    }

    #[test]
    fn rejects_wrong_request_id_and_error_response() {
        let (device, _) = test_device();
        let (_, ctx) = device.challenge_with(b"pssh", 1).unwrap();
        let session = [0x42u8; 16];
        let license = build_mock_license(
            &device.public_key(),
            &ctx.request_bytes,
            b"other-request-id",
            &session,
            &[(&[0u8; 16], &[1u8; 16])],
        );
        let err = device
            .parse_license(&ctx, &license)
            .unwrap_err()
            .to_string();
        assert!(err.contains("request_id"), "{err}");

        let err_resp = SignedMessage {
            r#type: Some(3),
            msg: Some(b"busy".to_vec()),
            signature: None,
            session_key: None,
            session_key_type: None,
            oemcrypto_core_message: None,
        }
        .encode_to_vec();
        let err = device
            .parse_license(&ctx, &err_resp)
            .unwrap_err()
            .to_string();
        assert!(
            err.contains("ERROR_RESPONSE") && err.contains("busy"),
            "{err}"
        );
    }

    #[test]
    fn parses_wvd_v1_and_v2() {
        let (device, _) = test_device();
        let der = device.private_key.to_pkcs8_der().unwrap();
        let key_der = der.as_bytes();
        let v2 = encode_wvd_v2(1, 3, key_der, &device.client_id_bytes);
        let parsed = parse_wvd(&v2).unwrap();
        assert_eq!(parsed.client_id_bytes, device.client_id_bytes);
        assert_eq!(parsed.security_level, 3);
        assert_eq!(parsed.device_type, 1);

        // Append v1 with VMP
        let mut v1 = Vec::new();
        v1.extend_from_slice(b"WVD");
        v1.push(1);
        v1.push(2);
        v1.push(3);
        v1.push(0);
        v1.extend_from_slice(&(key_der.len() as u16).to_be_bytes());
        v1.extend_from_slice(key_der);
        v1.extend_from_slice(&(device.client_id_bytes.len() as u16).to_be_bytes());
        v1.extend_from_slice(&device.client_id_bytes);
        let vmp = b"vmp-data";
        v1.extend_from_slice(&(vmp.len() as u16).to_be_bytes());
        v1.extend_from_slice(vmp);
        let parsed_v1 = parse_wvd(&v1).unwrap();
        assert_eq!(parsed_v1.device_type, 2);
        let client = parsed_v1.client_id().unwrap();
        assert_eq!(client.vmp_data.as_deref(), Some(vmp.as_slice()));

        assert!(parse_wvd(b"NOPE").is_err());
        let mut bad = v2.clone();
        bad[0] = b'X';
        assert!(parse_wvd(&bad).is_err());
        let mut trunc = v2.clone();
        trunc.truncate(20);
        assert!(parse_wvd(&trunc).is_err());
    }

    #[test]
    fn preserves_client_id_roundtrip() {
        let client = ClientIdentification {
            r#type: Some(1),
            token: Some(vec![1, 2, 3]),
            client_info: vec![],
            provider_client_token: Some(b"tok".to_vec()),
            license_counter: Some(7),
            client_capabilities: Some(vec![0xDE, 0xAD]),
            vmp_data: Some(vec![9, 9]),
            device_credentials: vec![vec![8, 8]],
        };
        let bytes = client.encode_to_vec();
        let decoded = ClientIdentification::decode(bytes.as_slice()).unwrap();
        assert_eq!(decoded, client);
        let _ = (RsaPrivateKey::new(&mut OsRng, 512), Sha256::digest(b"x"));
    }
}
