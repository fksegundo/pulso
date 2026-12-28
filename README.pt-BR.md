<p align="center">
  <img src="crates/rz-app/assets/pulso-icon.svg" width="84" alt="Logo do Pulso" />
</p>

<h1 align="center">Pulso</h1>

<p align="center">
  <strong>Cliente desktop nativo de WhatsApp para Linux em Rust & Slint.</strong><br/>
  Zero Electron. Desempenho nativo. Visual inspirado no Dracula.
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>Português (BR)</strong> · <a href="https://fksegundo.github.io/pulso/">Site</a> · <a href="https://fksegundo.github.io/pulso/cli/">Docs da CLI</a> · <a href="https://github.com/fksegundo/pulso/releases/latest">Download</a>
</p>

---

> **Aviso:** O Pulso é um cliente open-source independente e não oficial que implementa o protocolo multi-dispositivo do WhatsApp Web. Não possui vínculo com a Meta ou o WhatsApp. Use por sua conta e risco.

## Capturas de Tela

### Conexão / Pareamento
<p align="center">
  <img src="docs/assets/pairing-screen.png" width="760" alt="Tela de pareamento por QR Code do Pulso" />
</p>

### Conversas
<p align="center">
  <img src="docs/assets/chat-screen.png" width="760" alt="Interface principal de conversas do Pulso" />
</p>

### Status
<p align="center">
  <img src="docs/assets/status-screen.png" width="760" alt="Tela de Status do Pulso" />
</p>

### Configurações
<p align="center">
  <img src="docs/assets/settings-screen.png" width="760" alt="Tela de Configurações do Pulso" />
</p>

## Recursos

- **Nativo e Leve**: Escrito em Rust com interface [Slint](https://slint.dev/) acelerada por hardware (Skia) e banco local SQLite + FTS5 — sem Electron, sem Chromium.
- **Criptografia Ponta a Ponta**: Implementação própria sans-IO do handshake Noise, X3DH, Double Ratchet e Sender Keys para grupos.
- **Experiência Completa de Mensagens**:
  - Conversas individuais e grupos com confirmações de envio/entrega/leitura (`✓` / `✓✓`), indicador de digitação e presença online
  - Responder, editar, reagir, fixar, encaminhar múltiplas mensagens, copiar (seleção parcial ou completa), apagar pra mim e apagar para todos
  - Mídia rica: imagens, vídeos, documentos, figurinhas, GIFs, áudios com forma de onda inline e captura por microfone/câmera
  - Visualização e publicação de Status (Stories)
- **Interface Multilíngue**: Troca instantânea entre **Português**, **English** e **Español** nas Configurações.
- **Bandeja do Sistema e Segundo Plano**: Fecha para o system tray mantendo sincronização e notificações desktop ativas.
- **Busca e Compartilhamento de Contatos**: Busca global de mensagens, busca dentro da conversa, busca de contatos do WhatsApp por nome ou número e cartões de contato vCard clicáveis.
- **Atualizador Integrado com Permissão**: Verifica novas versões no [GitHub Releases](https://github.com/fksegundo/pulso/releases) e **sempre pede sua permissão** antes de baixar e atualizar o AppImage ou o binário.
- **Interface de Linha de Comando (`pulso-cli`)**: Rode um daemon headless leve (sem dependências gráficas) ou controle o Pulso Desktop aberto via Unix socket, com saída `--json` e stream NDJSON em tempo real (`listen`) para scripts e agentes locais.

## Instalação

### AppImage (Recomendado para Linux)

1. Baixe o arquivo `Pulso-*-x86_64.AppImage` mais recente em [GitHub Releases](https://github.com/fksegundo/pulso/releases/latest).
2. Dê permissão de execução e abra:

```bash
chmod +x Pulso-*-x86_64.AppImage
./Pulso-*-x86_64.AppImage
```

### Binário Avulso

Baixe `pulso-*-linux-x86_64.tar.gz` em [GitHub Releases](https://github.com/fksegundo/pulso/releases/latest), extraia e execute `./pulso`.

### Compilar do Código-Fonte

Requer Rust (definido em `rust-toolchain.toml`) e bibliotecas padrão de desenvolvimento gráfico no Linux (Skia/Wayland/X11/OpenGL). Utilitários opcionais em tempo de execução: `ffmpeg` / `ffplay` (miniaturas de vídeo e reprodução de áudio), `wl-copy` ou `xclip` (área de transferência).

```bash
git clone https://github.com/fksegundo/pulso.git
cd pulso
cargo build --release -p rz-app
./target/release/rz-app
```

## CLI (`pulso-cli`)

O `pulso-cli` permite enviar/receber mensagens, buscar conversas, gerenciar grupos e consumir eventos em tempo real pelo terminal — tanto **controlando o Pulso Desktop aberto** quanto rodando em modo **daemon headless** (sem dependências de Slint/Wayland/X11).

### Instalação

Baixe `pulso-cli-*-linux-x86_64.tar.gz` em [GitHub Releases](https://github.com/fksegundo/pulso/releases) (tags `cli-v*`), ou instale via Cargo:

```bash
cargo install --git https://github.com/fksegundo/pulso pulso-cli
```

### Uso Rápido

```bash
# Modo headless (exibe o QR no terminal na primeira vez; pule se o Pulso Desktop já estiver aberto)
pulso-cli daemon

pulso-cli status
pulso-cli send 5511999999999 "olá do terminal"
pulso-cli chats --unread --json
pulso-cli listen --events message --json   # stream NDJSON em tempo real para agentes e scripts
```

Veja a referência completa de comandos em [`crates/pulso-cli/README.md`](crates/pulso-cli/README.md), a [página de documentação da CLI](https://fksegundo.github.io/pulso/cli/) e a especificação do protocolo Unix socket em [`crates/rz-control/PROTOCOL.md`](crates/rz-control/PROTOCOL.md).

## Arquitetura

| Crate | Responsabilidade |
|---|---|
| `crates/rz-binary` | JIDs, nós binários e tabelas de tokens (sans-IO) |
| `crates/rz-noise` | Handshake Noise e framing cifrado (sans-IO) |
| `crates/rz-signal` | X3DH, Double Ratchet e Sender Keys de grupos (sans-IO) |
| `crates/rz-proto` | Definições protobuf (`prost`) |
| `crates/rz-client` | Conexão, pareamento QR, envio/recebimento, appstate e mídia |
| `crates/rz-store` | Persistência SQLite de chaves, conversas, mensagens, busca FTS5 e trava `flock` |
| `crates/rz-control` | Protocolo de controle NDJSON (servidor e cliente) sobre Unix domain socket |
| `crates/pulso-cli` | Daemon headless e interface de linha de comando para automação e agentes locais |
| `crates/rz-app` | Interface Slint, i18n, configurações, mídia e atualizador |

## Roadmap

Recursos planejados para versões futuras (sem prazos definidos):

- **Chamadas de Áudio e Vídeo**: Integração nativa de chamadas de voz e vídeo.
- **Suporte Multiconta**: Conectar e alternar entre várias contas do WhatsApp diretamente em Configurações → Contas.

## Licença

Distribuído sob a [Licença MIT](LICENSE).
