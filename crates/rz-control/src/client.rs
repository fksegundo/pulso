//! Cliente assíncrono do protocolo de controle.

use std::path::Path;

use serde_json::Value;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};

use crate::protocol::{Command, Request, Response};

#[derive(Debug, thiserror::Error)]
pub enum ControlError {
    #[error("não foi possível conectar em {0:?}: {1} (o Pulso/daemon está rodando?)")]
    Connect(std::path::PathBuf, std::io::Error),
    #[error("io: {0}")]
    Io(#[from] std::io::Error),
    #[error("resposta inválida: {0}")]
    Json(#[from] serde_json::Error),
    #[error("conexão encerrada pelo servidor")]
    Closed,
    #[error("{0}")]
    Remote(String),
}

type BoxedRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxedWrite = Box<dyn AsyncWrite + Unpin + Send>;

pub struct ControlClient {
    read: tokio::io::Lines<BufReader<BoxedRead>>,
    write: BoxedWrite,
    next_id: u64,
    /// Conta alvo das requisições (id ou apelido); None = padrão do servidor.
    account: Option<String>,
}

impl ControlClient {
    #[cfg(unix)]
    pub async fn connect(path: &Path) -> Result<Self, ControlError> {
        let stream = tokio::net::UnixStream::connect(path)
            .await
            .map_err(|e| ControlError::Connect(path.to_path_buf(), e))?;
        let (r, w) = stream.into_split();
        Ok(Self {
            read: BufReader::new(Box::new(r) as BoxedRead).lines(),
            write: Box::new(w),
            next_id: 1,
            account: None,
        })
    }

    #[cfg(windows)]
    pub async fn connect(path: &Path) -> Result<Self, ControlError> {
        let pipe_name = crate::server::windows_pipe_name(path);
        let stream = tokio::net::windows::named_pipe::ClientOptions::new()
            .open(&pipe_name)
            .map_err(|e| ControlError::Connect(path.to_path_buf(), e))?;
        let (r, w) = tokio::io::split(stream);
        Ok(Self {
            read: BufReader::new(Box::new(r) as BoxedRead).lines(),
            write: Box::new(w),
            next_id: 1,
            account: None,
        })
    }

    async fn send(&mut self, command: Command) -> Result<u64, ControlError> {
        let id = self.next_id;
        self.next_id += 1;
        let mut line = serde_json::to_vec(&Request {
            id: Some(id),
            account: self.account.clone(),
            command,
        })?;
        line.push(b'\n');
        self.write.write_all(&line).await?;
        Ok(id)
    }

    /// Define a conta alvo das próximas requisições.
    pub fn set_account(&mut self, account: Option<String>) {
        self.account = account;
    }

    /// Executa um comando e devolve o campo `data` da resposta.
    pub async fn call(&mut self, command: Command) -> Result<Value, ControlError> {
        let id = self.send(command).await?;
        let line = self.read.next_line().await?.ok_or(ControlError::Closed)?;
        let resp: Response = serde_json::from_str(&line)?;
        debug_assert_eq!(resp.id, Some(id));
        if resp.ok {
            Ok(resp.data.unwrap_or(Value::Null))
        } else {
            Err(ControlError::Remote(resp.error.unwrap_or_default()))
        }
    }

    /// Entra em modo de assinatura; use `next_event` em seguida.
    pub async fn subscribe(
        &mut self,
        chat: Option<String>,
        events: Vec<String>,
    ) -> Result<(), ControlError> {
        self.call(Command::Subscribe { chat, events })
            .await
            .map(|_| ())
    }

    /// Próximo evento (linha JSON bruta já parseada); `None` = servidor fechou.
    pub async fn next_event(&mut self) -> Result<Option<Value>, ControlError> {
        match self.read.next_line().await? {
            Some(line) => Ok(Some(serde_json::from_str(&line)?)),
            None => Ok(None),
        }
    }
}
