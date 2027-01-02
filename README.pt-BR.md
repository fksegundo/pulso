<p align="center">
  <img src="crates/rz-app/assets/pulso-icon.svg" width="84" alt="Logo do Pulso" />
</p>

<h1 align="center">Pulso</h1>

<p align="center">
  <strong>Cliente desktop nativo de WhatsApp e Telegram para Linux, Windows e macOS em Rust &amp; Slint.</strong><br/>
  Zero Electron. Desempenho nativo. Visual inspirado no Dracula.
</p>

<p align="center">
  <a href="README.md">English</a> · <strong>Português (BR)</strong> · <a href="https://fksegundo.github.io/pulso/">Site</a> · <a href="https://fksegundo.github.io/pulso/cli/">Docs da CLI</a> · <a href="https://github.com/fksegundo/pulso/releases/latest">Download</a>
</p>

---

> **Aviso:** O Pulso é um cliente open-source independente e não oficial que implementa o protocolo multi-dispositivo do WhatsApp Web. Não possui vínculo com a Meta ou o WhatsApp. Use por sua conta e risco.

## Capturas de Tela

### Onboarding de Primeiro Uso (Idioma e Plataforma)
<p align="center">
  <img src="docs/assets/onboarding-lang.png" width="760" alt="Seleção de idioma no primeiro uso do Pulso" />
</p>
<p align="center">
  <img src="docs/assets/onboarding-platform.png" width="760" alt="Escolha de plataforma: WhatsApp ou Telegram" />
</p>

### Múltiplas Contas e Login Telegram
<p align="center">
  <img src="docs/assets/telegram-login.png" width="760" alt="Barra de múltiplas contas e modal de login do Telegram no Pulso" />
</p>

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
  - Conversas individuais e grupos com confirmações de envio/entrega/leitura (`✓` / `✓✓`), indicador de digitação, presença online e **menções (`@`) resolvidas para o nome do usuário com link clicável para o perfil**
  - **Fixar conversas no topo** (inclusive na visão unificada *Todas*, com sync no Telegram) e **silenciar notificações por conversa** (8 horas, 1 semana ou sempre) via menu de contexto ou cabeçalho
  - Responder, editar, reagir, fixar, encaminhar múltiplas mensagens, copiar (seleção parcial ou completa), apagar pra mim e apagar para todos
  - **Mídia rica**: imagens e vídeos em boxes ampliados com player inline, documentos, GIFs, captura por microfone/câmera, **figurinhas animadas (WebP/WebM)** e **figurinhas com áudio** (botão de *unmute* inline)
  - **Transcrição de áudio sob demanda (Híbrida)**: clique em *✦ Transcrever* sem precisar ouvir o áudio — com seleção de idioma (Auto, PT, EN, ES ou ISO), cache local em SQLite, suporte a RPC nativo do Telegram, **OpenRouter** (modelos `:free` ou customizados), API Groq/OpenAI e motor **Whisper local offline** em Rust puro (`candle`)
  - Visualizador ampliado e publicação de Status (Stories), com filtro *Não vistos* e navegação contínua para o próximo contato não visto
- **Interface Multilíngue**: Troca instantânea entre **Português**, **English** e **Español** nas Configurações.
- **Bandeja do Sistema e Notificações Clicáveis**: Fecha para o system tray (Linux DBus/SNI e Windows) mantendo sincronização e notificações desktop ativas — clicar em uma notificação no KDE Plasma/Linux abre o Pulso direto na conversa e rola até a mensagem.
- **Busca e Compartilhamento de Contatos**: Busca global de mensagens, busca dentro da conversa, busca de contatos do WhatsApp por nome ou número e cartões de contato vCard clicáveis.
- **Atualizador Integrado com Permissão**: Verifica novas versões no [GitHub Releases](https://github.com/fksegundo/pulso/releases) e **sempre pede sua permissão** antes de baixar e atualizar (AppImage/tar.gz no Linux, `.exe` no Windows e `.dmg` no macOS).
- **Multiconta e Multimensageiro**: Conecte várias contas de WhatsApp **e Telegram** ao mesmo tempo — cada uma com banco, sessão e mídia próprios. Abas por conta na sidebar mais a caixa unificada "Todas" com selos de plataforma, troca de aba por `Ctrl+0..9`, encaminhamento entre contas (inclusive WhatsApp ↔ Telegram), busca global agregada e gerenciador completo em Configurações → Contas.
- **Protocolo Telegram Nativo**: Implementação própria sans-IO do MTProto 2.0 (`rz-tl` + `rz-mtproto`: codec Type Language, AES-256-IGE, Diffie-Hellman 2048 bits, SRP 2FA) com login por QR, telefone+código, senha de nuvem e token de bot — sem SDK do Telegram ou TDLib.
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

### Windows (Instalador `.exe` ou `.zip` Portátil)

Baixe `Pulso-*-x86_64-setup.exe` (instalador por usuário sem exigir permissão de administrador, já inclui `pulso.exe` e `pulso-cli.exe`) ou o pacote portátil `pulso-*-windows-x86_64.zip` em [GitHub Releases](https://github.com/fksegundo/pulso/releases/latest).

### macOS (Apple Silicon `.dmg` ou `.tar.gz`)

Baixe `Pulso-*-macos-arm64.dmg` em [GitHub Releases](https://github.com/fksegundo/pulso/releases/latest), abra a imagem e arraste **Pulso.app** para **Aplicativos** (ou baixe o tarball `pulso-*-macos-arm64.tar.gz`). Na primeira execução (binário open-source não assinado), libere a quarentena do Gatekeeper:

```bash
xattr -cr /Applications/Pulso.app
open /Applications/Pulso.app
```

### Compilar do Código-Fonte

Requer Rust (definido em `rust-toolchain.toml`), `protoc` e bibliotecas padrão de desenvolvimento gráfico da plataforma (Skia/Wayland/X11/OpenGL no Linux; MSVC no Windows; Xcode Command Line Tools no macOS). Utilitários opcionais em tempo de execução: `ffmpeg` / `ffplay` (miniaturas de vídeo, reprodução de áudio e decodificação de áudio para transcrição local).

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

# várias contas (WhatsApp + Telegram)
pulso-cli account add telegram             # login interativo (QR, telefone+código ou token de bot)
pulso-cli -a trabalho send 5511999999999 "oi"   # endereçamento por conta
pulso-cli forward MSG_ID --to @usuario --to-account telegram
```

Veja a referência completa de comandos em [`crates/pulso-cli/README.md`](crates/pulso-cli/README.md), a [página de documentação da CLI](https://fksegundo.github.io/pulso/cli/) e a especificação do protocolo Unix socket em [`crates/rz-control/PROTOCOL.md`](crates/rz-control/PROTOCOL.md).

## Contas Telegram

O login no Telegram exige credenciais de aplicativo (`api_id` / `api_hash`) do [my.telegram.org](https://my.telegram.org) (gratuitas, uma por usuário). Forneça pelo ambiente — valem para o app desktop, o daemon da CLI e novas contas:

```bash
export PULSO_TG_API_ID=12345678
export PULSO_TG_API_HASH=0123456789abcdef0123456789abcdef
```

Depois adicione a conta pelo botão **+** na barra de abas, por `pulso-cli account add telegram` ou em Configurações → Contas. Opções de login: QR code, telefone + código (+ senha de nuvem para 2FA) ou token de bot.

## Arquitetura

| Crate | Responsabilidade |
|---|---|
| `crates/rz-binary` | JIDs, nós binários e tabelas de tokens (sans-IO) |
| `crates/rz-noise` | Handshake Noise e framing cifrado (sans-IO) |
| `crates/rz-signal` | X3DH, Double Ratchet e Sender Keys de grupos (sans-IO) |
| `crates/rz-proto` | Definições protobuf (`prost`) |
| `crates/rz-tl` | Codec Type Language do Telegram e schema RPC tipado (sans-IO) |
| `crates/rz-mtproto` | MTProto 2.0: AES-256-IGE, auth key DH-2048, SRP 2FA, framing de sessão (sans-IO) |
| `crates/rz-client` | Conexão WhatsApp, pareamento QR, envio/recebimento, appstate e mídia |
| `crates/rz-telegram` | Cliente Telegram assíncrono: auth (QR/telefone/2FA/bot), updates, mídia, grupos |
| `crates/rz-store` | Persistência SQLite de chaves, conversas, mensagens, transcrições, sessões/peers Telegram, busca FTS5 e trava exclusiva (`flock` / `LockFileEx`) |
| `crates/rz-hub` | Unificação multiconta: `AccountBackend`, registro, pin/mute e encaminhamento entre plataformas |
| `crates/rz-control` | Protocolo de controle NDJSON (servidor e cliente) sobre Unix domain socket / Windows Named Pipe |
| `crates/pulso-cli` | Daemon headless e interface de linha de comando para automação e agentes locais |
| `crates/rz-app` | Interface Slint, i18n, abas por conta, configurações, mídia e atualizador |

## Roadmap

Recursos planejados para versões futuras (sem prazos definidos):

- **Chamadas de Áudio e Vídeo**: Integração nativa de chamadas de voz e vídeo.
- **Integração Telegram mais Profunda**: Cobertura de stories/canais, edição de perfil Telegram e metadados de mídia mais ricos.

## Licença

Distribuído sob a [Licença MIT](LICENSE).
