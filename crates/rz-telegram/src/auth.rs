//! Fluxos de autenticação: QR, telefone+código, senha 2FA (SRP) e bot token.
//!
//! Todos terminam em `auth.authorization`, que grava a sessão no store e
//! emite `TgEvent::Authorized`. A primeira RPC de cada conexão vai embrulhada
//! em `invokeWithLayer`+`initConnection`, como exige o `MTProto`.

use rz_mtproto::srp::{compute_check, SrpParams};
use rz_tl::{api, Object};

use crate::error::{Result, TgError};
use crate::{TgClient, TgEvent, TgState};

/// Resultado de uma etapa de autenticação.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AuthOutcome {
    /// Login concluído.
    Done,
    /// A conta tem 2FA — chamar `submit_password`.
    NeedPassword { hint: String },
    /// Código incorreto/expirado — pedir novamente.
    NeedCode,
}

/// Dados do fluxo telefone+código em andamento.
#[derive(Clone, Debug)]
pub(crate) struct PhoneFlow {
    pub phone: String,
    pub phone_code_hash: String,
}

impl TgClient {
    /// Envia a RPC embrulhada em `initConnection` quando é a primeira da
    /// conexão — exigência do `MTProto` para negociar a camada da API.
    pub(crate) async fn invoke_init_once(&self, query: Object) -> Result<Object> {
        self.invoke(&api::init_query(self.shared().api_id, query))
            .await
    }

    /// Finaliza qualquer fluxo: grava sessão e emite eventos.
    pub(crate) fn finish_authorization(&self, authorization: &Object) -> Result<()> {
        let user = authorization
            .get_object("user")
            .ok_or(TgError::Internal("authorization sem user".into()))?;
        crate::peers::ingest_user(self, user);
        let user_id = user.get_i64("id").unwrap_or(0);
        let username = user.get_str("username").map(str::to_string);
        let first = user.get_str("first_name").unwrap_or("").trim();
        let last = user.get_str("last_name").unwrap_or("").trim();
        let display_name = [first, last]
            .into_iter()
            .filter(|part| !part.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let display_name = if display_name.is_empty() {
            username.clone()
        } else {
            Some(display_name)
        };

        let mut sess = self.store().tg_session()?.unwrap_or_default();
        sess.user_id = Some(user_id);
        sess.username.clone_from(&username);
        sess.phone = user.get_str("phone").map(str::to_string);
        sess.display_name.clone_from(&display_name);
        sess.is_bot = user.bool_field("bot");
        sess.api_id = Some(self.shared().api_id);
        sess.api_hash = Some(self.shared().api_hash.clone());
        self.store().save_tg_session(&sess)?;

        *self
            .phone_flow()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;

        self.emit(TgEvent::Authorized {
            user_id,
            username,
            display_name,
        });
        self.set_state(TgState::Connected);
        let this = self.clone();
        tokio::spawn(async move {
            if let Err(e) = this.sync_dialogs().await {
                tracing::warn!(%e, "sync pós-autorização de diálogos falhou");
            }
        });
        Ok(())
    }

    // ------------------------------------------------------------------
    // Telefone + código SMS/app
    // ------------------------------------------------------------------

    /// Envia o código de login para o telefone (SMS ou app Telegram).
    pub async fn auth_send_phone(&self, phone: &str) -> Result<()> {
        self.ensure_connected().await?;
        let query = api::auth_send_code(phone, self.shared().api_id, &self.shared().api_hash);
        let sent = self.invoke(&query).await?;
        match sent.name.as_str() {
            "auth.sentCode" => {
                let hash = sent
                    .get_str("phone_code_hash")
                    .ok_or(TgError::Internal("sentCode sem hash".into()))?
                    .to_string();
                let code_type = sent.get_object("type").map_or_else(
                    || "sms".into(),
                    |t| t.name.replace("auth.sentCodeType", "").to_lowercase(),
                );
                *self
                    .phone_flow()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(PhoneFlow {
                    phone: phone.to_string(),
                    phone_code_hash: hash,
                });
                self.set_state(TgState::AwaitingCode {
                    phone: phone.to_string(),
                    code_type,
                });
                Ok(())
            }
            "auth.sentCodeSuccess" => {
                let auth = sent.get_object("authorization").ok_or(TgError::Internal(
                    "sentCodeSuccess sem authorization".into(),
                ))?;
                self.finish_authorization(&auth.clone())
            }
            other => Err(TgError::Internal(format!("sendCode inesperado: {other}"))),
        }
    }

    /// Valida o código recebido. Pode concluir o login ou revelar 2FA.
    pub async fn auth_submit_code(&self, code: &str) -> Result<AuthOutcome> {
        let flow = self
            .phone_flow()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
            .ok_or(TgError::InvalidState(
                "nenhum login por telefone em andamento",
            ))?;
        let query = api::auth_sign_in(&flow.phone, &flow.phone_code_hash, code);
        match self.invoke(&query).await {
            Ok(result) if result.name == "auth.authorization" => {
                self.finish_authorization(&result)?;
                Ok(AuthOutcome::Done)
            }
            Ok(result) if result.name == "auth.authorizationSignUpRequired" => Err(
                TgError::Internal("número não registrado no Telegram".into()),
            ),
            Ok(result) => Err(TgError::Internal(format!(
                "signIn inesperado: {}",
                result.name
            ))),
            Err(TgError::Rpc { message, .. }) if message == "SESSION_PASSWORD_NEEDED" => {
                let hint = self.fetch_password_hint().await?;
                self.set_state(TgState::AwaitingPassword { hint: hint.clone() });
                Ok(AuthOutcome::NeedPassword { hint })
            }
            Err(TgError::Rpc { message, .. }) if message == "PHONE_CODE_EXPIRED" => {
                *self
                    .phone_flow()
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
                self.set_state(TgState::AwaitingPhone);
                Err(TgError::Internal(
                    "código expirado — solicite um novo código".into(),
                ))
            }
            Err(TgError::Rpc { message, .. }) if message.starts_with("PHONE_CODE") => {
                Ok(AuthOutcome::NeedCode)
            }
            Err(e) => Err(e),
        }
    }

    async fn fetch_password_hint(&self) -> Result<String> {
        let password = self.invoke(&Object::new("account.getPassword")).await?;
        Ok(password.get_str("hint").unwrap_or("").to_string())
    }

    // ------------------------------------------------------------------
    // Senha de nuvem (2FA) via SRP 6a
    // ------------------------------------------------------------------

    /// Valida a senha de nuvem quando a conta tem 2FA ativa.
    pub async fn auth_submit_password(&self, password: &str) -> Result<AuthOutcome> {
        let account_password = self.invoke(&Object::new("account.getPassword")).await?;
        if !account_password.bool_field("has_password") {
            return Err(TgError::InvalidState("conta não tem senha de nuvem"));
        }
        let algo = account_password
            .get_object("current_algo")
            .ok_or(TgError::Internal(
                "account.password sem current_algo".into(),
            ))?;
        if algo.name != "passwordKdfAlgoSHA256SHA256PBKDF2HMACSHA512iter100000SHA256ModPow" {
            return Err(TgError::Internal(format!("kdf inesperado: {}", algo.name)));
        }
        let params = SrpParams {
            g: algo.get_i32("g").unwrap_or(0),
            p: algo.get_bytes("p").unwrap_or(&[]).to_vec(),
            salt1: algo.get_bytes("salt1").unwrap_or(&[]).to_vec(),
            salt2: algo.get_bytes("salt2").unwrap_or(&[]).to_vec(),
            srp_b: account_password.get_bytes("srp_B").unwrap_or(&[]).to_vec(),
            srp_id: account_password.get_i64("srp_id").unwrap_or(0),
            secure_random: account_password
                .get_bytes("secure_random")
                .unwrap_or(&[])
                .to_vec(),
        };
        let check = compute_check(&params, password.as_bytes(), None)?;
        let input = Object::new("inputCheckPasswordSRP")
            .field("srp_id", check.srp_id)
            .field("A", check.a)
            .field("M1", check.m1.to_vec());
        let query = api::auth_check_password(input);
        match self.invoke(&query).await {
            Ok(result) if result.name == "auth.authorization" => {
                self.finish_authorization(&result)?;
                Ok(AuthOutcome::Done)
            }
            Ok(result) => Err(TgError::Internal(format!(
                "checkPassword inesperado: {}",
                result.name
            ))),
            Err(TgError::Rpc { message, .. }) if message == "PASSWORD_HASH_INVALID" => {
                Err(TgError::Internal("senha incorreta".into()))
            }
            Err(e) => Err(e),
        }
    }

    // ------------------------------------------------------------------
    // Bot token
    // ------------------------------------------------------------------

    /// Autentica como bot — sem código nem senha, direto com o token do
    /// `BotFather`.
    pub async fn auth_bot_token(&self, bot_token: &str) -> Result<AuthOutcome> {
        self.ensure_connected().await?;
        let query = api::auth_import_bot_authorization(
            self.shared().api_id,
            &self.shared().api_hash,
            bot_token,
        );
        let result = self.invoke(&query).await?;
        if result.name == "auth.authorization" {
            self.finish_authorization(&result)?;
            Ok(AuthOutcome::Done)
        } else {
            Err(TgError::Internal(format!(
                "importBotAuthorization inesperado: {}",
                result.name
            )))
        }
    }

    // ------------------------------------------------------------------
    // QR login
    // ------------------------------------------------------------------

    /// Inicia login por QR: devolve a URL `tg://login?token=...` para
    /// renderizar e inicia a tarefa que acompanha escaneamento/expiração.
    pub async fn auth_start_qr(&self) -> Result<String> {
        self.ensure_connected().await?;
        let token = self.export_login_token().await?;
        self.spawn_qr_watcher();
        self.set_state(TgState::AwaitingQrScan);
        Ok(format!("tg://login?token={token}"))
    }

    async fn export_login_token(&self) -> Result<String> {
        let query = api::auth_export_login_token(self.shared().api_id, &self.shared().api_hash);
        let result = self.invoke(&query).await?;
        match result.name.as_str() {
            "auth.loginToken" => {
                let token = result
                    .get_bytes("token")
                    .ok_or(TgError::Internal("loginToken sem token".into()))?;
                Ok(base64_url(token))
            }
            "auth.loginTokenMigrateTo" => {
                let dc = result.get_i32("dc_id").unwrap_or(0);
                tracing::info!(dc, "qr login pede migração");
                self.migrate_pub(dc).await?;
                let token = result
                    .get_bytes("token")
                    .ok_or(TgError::Internal("migrate sem token".into()))?
                    .to_vec();
                let imported = self.invoke(&api::auth_import_login_token(&token)).await?;
                if imported.name == "auth.loginTokenSuccess" {
                    if let Some(auth) = imported.get_object("authorization") {
                        self.finish_authorization(&auth.clone())?;
                        return Ok(String::new());
                    }
                }
                Box::pin(self.export_login_token()).await
            }
            "auth.loginTokenSuccess" => Err(TgError::Internal(
                "qr já escaneado antes da exibição".into(),
            )),
            other => Err(TgError::Internal(format!("exportLoginToken: {other}"))),
        }
    }

    /// Vigia o login QR: o servidor empurra `updateLoginToken` quando o
    /// telefone escaneia; reexportar o token conclui. Tokens expiram em
    /// ~30s — a tarefa emite tokens novos pela mesma via de eventos.
    fn spawn_qr_watcher(&self) {
        let this = self.clone();
        tokio::spawn(async move {
            // espera o updateLoginToken (empurrado no scan) com refresh de
            // token a cada 25s; timeout total generoso de 5min
            for _ in 0..12 {
                tokio::select! {
                    () = tokio::time::sleep(std::time::Duration::from_secs(25)) => {}
                    () = this.shared().qr_notify.notified() => {}
                }
                if this.state() != TgState::AwaitingQrScan {
                    return;
                }
                let query =
                    api::auth_export_login_token(this.shared().api_id, &this.shared().api_hash);
                match this.invoke(&query).await {
                    Ok(result) => match result.name.as_str() {
                        "auth.loginTokenSuccess" => {
                            if let Some(auth) = result.get_object("authorization") {
                                let _ = this.finish_authorization(&auth.clone());
                            }
                            return;
                        }
                        "auth.loginTokenMigrateTo" => {
                            let dc = result.get_i32("dc_id").unwrap_or(0);
                            let Some(token) = result.get_bytes("token").map(<[u8]>::to_vec) else {
                                continue;
                            };
                            tracing::info!(dc, "qr login migrando para DC da conta");
                            if let Err(e) = this.migrate_pub(dc).await {
                                tracing::warn!(%e, dc, "migração de DC no QR falhou");
                                continue;
                            }
                            match this.invoke(&api::auth_import_login_token(&token)).await {
                                Ok(imported) if imported.name == "auth.loginTokenSuccess" => {
                                    if let Some(auth) = imported.get_object("authorization") {
                                        let _ = this.finish_authorization(&auth.clone());
                                    }
                                    return;
                                }
                                Err(TgError::Rpc { message, .. })
                                    if message == "SESSION_PASSWORD_NEEDED" =>
                                {
                                    let hint = this.fetch_password_hint().await.unwrap_or_default();
                                    this.set_state(TgState::AwaitingPassword { hint });
                                    return;
                                }
                                Ok(_) => {}
                                Err(e) => {
                                    tracing::warn!(%e, "importLoginToken após migração falhou");
                                }
                            }
                        }
                        "auth.loginToken" => {
                            if let Some(token) = result.get_bytes("token") {
                                this.emit(TgEvent::QrToken(format!(
                                    "tg://login?token={}",
                                    base64_url(token)
                                )));
                            }
                        }
                        _ => {}
                    },
                    Err(TgError::Rpc { message, .. }) if message == "SESSION_PASSWORD_NEEDED" => {
                        let hint = this.fetch_password_hint().await.unwrap_or_default();
                        this.set_state(TgState::AwaitingPassword { hint });
                        return;
                    }
                    Err(e) => {
                        tracing::debug!(%e, "refresh de qr token falhou");
                    }
                }
            }
        });
    }

    // ------------------------------------------------------------------
    // Suporte interno
    // ------------------------------------------------------------------

    pub(crate) async fn ensure_connected(&self) -> Result<()> {
        if self.connection().await.is_none() {
            self.connect().await?;
        }
        Ok(())
    }

    /// Migração exposta aos fluxos de auth (login QR pode cruzar DCs).
    pub(crate) async fn migrate_pub(&self, dc: i32) -> Result<()> {
        self.migrate(dc).await
    }

    fn phone_flow(&self) -> &std::sync::Mutex<Option<PhoneFlow>> {
        self.phone_flow_ref()
    }
}

fn base64_url(bytes: &[u8]) -> String {
    use std::fmt::Write;
    // base64url sem padding — alfabeto do tg://login
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";
    let mut out = String::with_capacity(bytes.len() * 4 / 3 + 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        let chars = match chunk.len() {
            1 => 2,
            2 => 3,
            _ => 4,
        };
        for i in 0..chars {
            let shift = 18 - 6 * i;
            let _ = out.write_char(ALPHABET[(n >> shift) as usize & 0x3f] as char);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn base64_url_alphabet_e_padding() {
        // vetor conhecido: "hello" -> aGVsbG8
        assert_eq!(base64_url(b"hello"), "aGVsbG8");
        assert_eq!(base64_url(&[0xff, 0xee]), "_-4");
        // sem padding '=' no final nunca
        assert!(!base64_url(b"a").contains('='));
    }
}
