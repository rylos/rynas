//! The MQTT broker's password (V5, D-SV-MQTT, `docs/surveillance/v5-work-packages.md`): sealed
//! with rynasd's age key next to the cameras' credentials (`<state>/surveillance/secrets.json`,
//! [`SealedFile::mqtt`]), never returned, delivered unsealed to the plugin's
//! `internal/mqtt-secret` on change and at every start of the plugin (it keeps it in RAM only).

use axum::Json;
use axum::http::HeaderMap;
use axum::routing::get;
use axum::Router;
use rynas_api_types::surveillance::internal::{INTERNAL_MQTT_SECRET, MqttSecretDelivery};
use rynas_api_types::surveillance::{MqttSecretInput, MqttSecretState};
use std::collections::BTreeMap;
use zeroize::{Zeroize, Zeroizing};

use super::{CALL_TIMEOUT, SealedEntry, Svc, Vault, audit, b64, call, now_ms, svc};
use crate::ops::{Error, Res};
use base64::Engine as _;

impl Vault {
    /// Seals and stores the broker's password.
    pub fn mqtt_put(&self, password: &str) -> Result<(), String> {
        let mut m = BTreeMap::from([("password".to_string(), password.to_string())]);
        let sealed = self.sb.seal(&m).map(|s| b64().encode(s));
        m.values_mut().for_each(Zeroize::zeroize);
        let sealed = sealed?;
        let _g = self.guard();
        let mut f = self.read()?;
        f.mqtt = Some(SealedEntry { username: String::new(), sealed, changed_ms: now_ms() });
        self.write(&f)
    }

    /// Whether a broker password is stored.
    pub fn mqtt_state(&self) -> Result<MqttSecretState, String> {
        Ok(MqttSecretState { set: self.read()?.mqtt.is_some() })
    }

    /// Removes it; `false` when there was none.
    pub fn mqtt_remove(&self) -> Result<bool, String> {
        let _g = self.guard();
        let mut f = self.read()?;
        if f.mqtt.take().is_none() {
            return Ok(false);
        }
        self.write(&f)?;
        Ok(true)
    }

    /// The delivery for the plugin: the password unsealed, `None` without one (or when it does
    /// not open: a warning, set it again).
    pub fn mqtt_delivery(&self) -> Result<MqttSecretDelivery, String> {
        let f = self.read()?;
        let password = match f.mqtt.as_ref().map(|e| self.unseal(e)) {
            None => None,
            Some(Ok(p)) => Some(p),
            Some(Err(_)) => {
                tracing::warn!("surveillance: the sealed MQTT password is damaged: set it again");
                None
            }
        };
        Ok(MqttSecretDelivery { password })
    }
}

/// A broker password as the route takes it: refused with the field named, never the value.
pub fn check_password(input: &MqttSecretInput) -> Res<()> {
    if input.password.is_empty() || input.password.len() > 256 || input.password.chars().any(char::is_control) {
        return Err(Error::invalid("password", "a password of 1 to 256 characters, without control characters"));
    }
    Ok(())
}

impl Svc {
    /// The broker's password (or its absence) to the plugin, unless its process is known to be
    /// stopped (it gets it when it starts). Errors are logged, never with the password.
    pub async fn deliver_mqtt(&self, why: &str) {
        if !self.installed().await || self.asleep() {
            return;
        }
        let (v, sock) = (self.vault.clone(), self.paths.socket.clone());
        let r = crate::apps::blocking(move || {
            let mut d = v.mqtt_delivery()?;
            let body = serde_json::to_vec(&d).map(Zeroizing::new).map_err(|e| e.to_string());
            if let Some(p) = d.password.as_mut() {
                p.zeroize();
            }
            call(&sock, INTERNAL_MQTT_SECRET, &body?, CALL_TIMEOUT)
        })
        .await;
        match r {
            Ok(Some((s, _))) if (200..300).contains(&s) => tracing::debug!("surveillance: MQTT password delivered ({why})"),
            Ok(Some((s, _))) => tracing::warn!("surveillance: the plugin answered {s} to the MQTT password ({why})"),
            Ok(None) => tracing::debug!("surveillance: no socket: the MQTT password goes when the plugin starts"),
            Err(e) => tracing::warn!("surveillance: the MQTT password was not delivered ({why}): {e}"),
        }
    }
}

/// `GET /v1/surveillance/mqtt/secret` (administrators): set or not.
async fn secret_get(hd: HeaderMap) -> Res<Json<MqttSecretState>> {
    let s = svc()?;
    s.admin(&hd, "the MQTT password").await?;
    s.require().await?;
    let v = s.vault.clone();
    Ok(Json(crate::apps::blocking(move || v.mqtt_state()).await.map_err(Error::internal)?))
}

/// `PUT /v1/surveillance/mqtt/secret` (administrators): seal, store, deliver.
async fn secret_put(hd: HeaderMap, Json(body): Json<MqttSecretInput>) -> Res<Json<MqttSecretState>> {
    let s = svc()?;
    let who = s.admin(&hd, "the MQTT password").await?;
    s.require().await?;
    check_password(&body)?;
    {
        let _g = s.lock.lock().await;
        let v = s.vault.clone();
        crate::apps::blocking(move || {
            let mut input = body;
            let r = v.mqtt_put(&input.password);
            input.password.zeroize();
            r
        })
        .await
        .map_err(Error::internal)?;
    }
    s.deliver_mqtt("password set").await;
    audit(&who, "mqtt-password-set", "broker");
    Ok(Json(MqttSecretState { set: true }))
}

/// `DELETE /v1/surveillance/mqtt/secret` (administrators).
async fn secret_delete(hd: HeaderMap) -> Res<Json<MqttSecretState>> {
    let s = svc()?;
    let who = s.admin(&hd, "the MQTT password").await?;
    s.require().await?;
    let had = {
        let _g = s.lock.lock().await;
        let v = s.vault.clone();
        crate::apps::blocking(move || v.mqtt_remove()).await.map_err(Error::internal)?
    };
    if had {
        s.deliver_mqtt("password removed").await;
        audit(&who, "mqtt-password-removed", "broker");
    }
    Ok(Json(MqttSecretState { set: false }))
}

pub fn router() -> Router {
    Router::new().route("/v1/surveillance/mqtt/secret", get(secret_get).put(secret_put).delete(secret_delete))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_password_is_sealed_and_never_in_the_file() {
        let d = tempfile::tempdir().unwrap();
        let v = Vault::open(d.path(), &d.path().join("notify")).unwrap();
        assert!(!v.mqtt_state().unwrap().set);
        assert_eq!(v.mqtt_delivery().unwrap().password, None);
        v.mqtt_put("broker-pass-77").unwrap();
        assert!(v.mqtt_state().unwrap().set);
        let raw = std::fs::read_to_string(&v.path).unwrap();
        assert!(!raw.contains("broker-pass-77"), "sealed on disk");
        assert_eq!(v.mqtt_delivery().unwrap().password.as_deref(), Some("broker-pass-77"));
        assert!(!format!("{:?}", v.mqtt_delivery().unwrap()).contains("broker-pass-77"));
        // the cameras' credentials live beside it untouched
        assert!(v.delivery().unwrap().secrets.is_empty());
        assert!(v.mqtt_remove().unwrap());
        assert!(!v.mqtt_remove().unwrap());
        assert_eq!(v.mqtt_delivery().unwrap().password, None);
    }

    #[test]
    fn passwords_are_checked_without_echo() {
        assert!(check_password(&MqttSecretInput { password: "ok".into() }).is_ok());
        for bad in ["", "a\nb"] {
            let e = check_password(&MqttSecretInput { password: bad.into() }).unwrap_err();
            assert!(!format!("{e:?}").contains("a\nb"));
        }
        assert!(check_password(&MqttSecretInput { password: "x".repeat(257) }).is_err());
    }
}
