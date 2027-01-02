//! Construtores de conveniência para RPCs frequentes da API Telegram.
//!
//! O schema embutido contém todos os construtores/métodos do layer; estes
//! atalhos cobrem o fluxo principal usado pelo cliente e servem de exemplos
//! tipados de preenchimento de flags e vetores.

use crate::{Object, Value, API_LAYER};

fn vec_long(values: Vec<i64>) -> Value {
    Value::Vector(values.into_iter().map(Value::Long).collect())
}

fn vec_int(values: Vec<i32>) -> Value {
    Value::Vector(values.into_iter().map(Value::Int).collect())
}

/// `initConnection` com identificação estável do cliente Pulso.
#[must_use]
pub fn init_connection(api_id: i32, query: Object) -> Object {
    Object::new("initConnection")
        .field("api_id", api_id)
        .field("device_model", "Pulso Desktop")
        .field("system_version", "Linux")
        .field("app_version", env!("CARGO_PKG_VERSION"))
        .field("system_lang_code", "pt-BR")
        .field("lang_pack", "")
        .field("lang_code", "pt-BR")
        .field("query", query)
}

/// `invokeWithLayer` + `initConnection`, forma exigida na primeira RPC.
#[must_use]
pub fn init_query(api_id: i32, query: Object) -> Object {
    crate::mtproto::invoke_with_layer(API_LAYER, init_connection(api_id, query))
}

#[must_use]
pub fn code_settings() -> Object {
    Object::new("codeSettings")
}

#[must_use]
pub fn auth_send_code(phone: &str, api_id: i32, api_hash: &str) -> Object {
    Object::new("auth.sendCode")
        .field("phone_number", phone)
        .field("api_id", api_id)
        .field("api_hash", api_hash)
        .field("settings", code_settings())
}

#[must_use]
pub fn auth_sign_in(phone: &str, phone_code_hash: &str, code: &str) -> Object {
    Object::new("auth.signIn")
        .field("phone_number", phone)
        .field("phone_code_hash", phone_code_hash)
        .field("phone_code", code)
}

#[must_use]
pub fn auth_check_password(password: Object) -> Object {
    Object::new("auth.checkPassword").field("password", password)
}

#[must_use]
pub fn auth_export_login_token(api_id: i32, api_hash: &str) -> Object {
    Object::new("auth.exportLoginToken")
        .field("api_id", api_id)
        .field("api_hash", api_hash)
        .field("except_ids", Vec::<Value>::new())
}

#[must_use]
pub fn auth_import_login_token(token: &[u8]) -> Object {
    Object::new("auth.importLoginToken").field("token", token)
}

#[must_use]
pub fn auth_import_bot_authorization(api_id: i32, api_hash: &str, bot_token: &str) -> Object {
    Object::new("auth.importBotAuthorization")
        .field("flags", 0)
        .field("api_id", api_id)
        .field("api_hash", api_hash)
        .field("bot_auth_token", bot_token)
}

#[must_use]
pub fn auth_export_authorization(dc_id: i32) -> Object {
    Object::new("auth.exportAuthorization").field("dc_id", dc_id)
}

#[must_use]
pub fn auth_import_authorization(id: i64, bytes: &[u8]) -> Object {
    Object::new("auth.importAuthorization")
        .field("id", id)
        .field("bytes", bytes)
}

#[must_use]
pub fn input_peer_self() -> Object {
    Object::new("inputPeerSelf")
}

#[must_use]
pub fn input_peer_empty() -> Object {
    Object::new("inputPeerEmpty")
}

#[must_use]
pub fn input_peer_user(user_id: i64, access_hash: i64) -> Object {
    Object::new("inputPeerUser")
        .field("user_id", user_id)
        .field("access_hash", access_hash)
}

#[must_use]
pub fn input_peer_chat(chat_id: i64) -> Object {
    Object::new("inputPeerChat").field("chat_id", chat_id)
}

#[must_use]
pub fn input_peer_channel(channel_id: i64, access_hash: i64) -> Object {
    Object::new("inputPeerChannel")
        .field("channel_id", channel_id)
        .field("access_hash", access_hash)
}

#[must_use]
pub fn input_user_self() -> Object {
    Object::new("inputUserSelf")
}

#[must_use]
pub fn input_user(user_id: i64, access_hash: i64) -> Object {
    Object::new("inputUser")
        .field("user_id", user_id)
        .field("access_hash", access_hash)
}

#[must_use]
pub fn input_channel(channel_id: i64, access_hash: i64) -> Object {
    Object::new("inputChannel")
        .field("channel_id", channel_id)
        .field("access_hash", access_hash)
}

#[must_use]
pub fn messages_get_dialogs(offset_peer: Object, limit: i32) -> Object {
    Object::new("messages.getDialogs")
        .field("offset_date", 0)
        .field("offset_id", 0)
        .field("offset_peer", offset_peer)
        .field("limit", limit)
        .field("hash", 0i64)
}

#[must_use]
pub fn messages_toggle_dialog_pin(peer: Object, pinned: bool) -> Object {
    let dialog_peer = Object::new("inputDialogPeer").field("peer", peer);
    Object::new("messages.toggleDialogPin")
        .flag("pinned", pinned)
        .field("peer", dialog_peer)
}

#[must_use]
pub fn account_update_notify_settings(peer: Object, mute_until: i32) -> Object {
    let notify_peer = Object::new("inputNotifyPeer").field("peer", peer);
    let settings = Object::new("inputPeerNotifySettings").field("mute_until", mute_until);
    Object::new("account.updateNotifySettings")
        .field("peer", notify_peer)
        .field("settings", settings)
}

#[must_use]
pub fn messages_transcribe_audio(peer: Object, msg_id: i32) -> Object {
    Object::new("messages.transcribeAudio")
        .field("peer", peer)
        .field("msg_id", msg_id)
}

#[must_use]
pub fn messages_get_history(peer: Object, offset_id: i32, limit: i32) -> Object {
    Object::new("messages.getHistory")
        .field("peer", peer)
        .field("offset_id", offset_id)
        .field("offset_date", 0)
        .field("add_offset", 0)
        .field("limit", limit)
        .field("max_id", 0)
        .field("min_id", 0)
        .field("hash", 0i64)
}

#[must_use]
pub fn messages_send_message(peer: Object, message: &str, random_id: i64) -> Object {
    Object::new("messages.sendMessage")
        .field("peer", peer)
        .field("message", message)
        .field("random_id", random_id)
}

#[must_use]
pub fn input_reply_to_message(id: i32) -> Object {
    Object::new("inputReplyToMessage").field("reply_to_msg_id", id)
}

#[must_use]
pub fn messages_send_reply(
    peer: Object,
    message: &str,
    reply_to_msg_id: i32,
    random_id: i64,
) -> Object {
    messages_send_message(peer, message, random_id)
        .field("reply_to", input_reply_to_message(reply_to_msg_id))
}

#[must_use]
pub fn messages_send_media(peer: Object, media: Object, caption: &str, random_id: i64) -> Object {
    Object::new("messages.sendMedia")
        .field("peer", peer)
        .field("media", media)
        .field("message", caption)
        .field("random_id", random_id)
}

#[must_use]
pub fn messages_edit_message(peer: Object, id: i32, message: &str) -> Object {
    Object::new("messages.editMessage")
        .field("peer", peer)
        .field("id", id)
        .field("message", message)
}

#[must_use]
pub fn messages_delete_messages(ids: Vec<i32>, revoke: bool) -> Object {
    Object::new("messages.deleteMessages")
        .field("revoke", revoke)
        .field("id", vec_int(ids))
}

#[must_use]
pub fn messages_read_history(peer: Object, max_id: i32) -> Object {
    Object::new("messages.readHistory")
        .field("peer", peer)
        .field("max_id", max_id)
}

#[must_use]
pub fn send_message_typing() -> Object {
    Object::new("sendMessageTypingAction")
}

#[must_use]
pub fn send_message_record_audio() -> Object {
    Object::new("sendMessageRecordAudioAction")
}

#[must_use]
pub fn messages_set_typing(peer: Object, action: Object) -> Object {
    Object::new("messages.setTyping")
        .field("peer", peer)
        .field("action", action)
}

#[must_use]
pub fn messages_send_reaction(peer: Object, msg_id: i32, emoji: &str) -> Object {
    let reaction = Object::new("reactionEmoji").field("emoticon", emoji);
    Object::new("messages.sendReaction")
        .field("peer", peer)
        .field("msg_id", msg_id)
        .field("reaction", vec![Value::Object(reaction)])
}

#[must_use]
pub fn messages_search(peer: Object, query: &str, limit: i32) -> Object {
    Object::new("messages.search")
        .field("peer", peer)
        .field("q", query)
        .field("filter", Object::new("inputMessagesFilterEmpty"))
        .field("min_date", 0)
        .field("max_date", 0)
        .field("offset_id", 0)
        .field("add_offset", 0)
        .field("limit", limit)
        .field("max_id", 0)
        .field("min_id", 0)
        .field("hash", 0i64)
}

#[must_use]
pub fn messages_create_chat(title: &str, users: Vec<Object>) -> Object {
    Object::new("messages.createChat")
        .field(
            "users",
            users.into_iter().map(Value::Object).collect::<Vec<_>>(),
        )
        .field("title", title)
}

#[must_use]
pub fn messages_get_full_chat(chat_id: i64) -> Object {
    Object::new("messages.getFullChat").field("chat_id", chat_id)
}

#[must_use]
pub fn messages_edit_chat_title(chat_id: i64, title: &str) -> Object {
    Object::new("messages.editChatTitle")
        .field("chat_id", chat_id)
        .field("title", title)
}

#[must_use]
pub fn messages_export_chat_invite(peer: Object) -> Object {
    Object::new("messages.exportChatInvite").field("peer", peer)
}

#[must_use]
pub fn channels_create_channel(title: &str, about: &str, megagroup: bool) -> Object {
    Object::new("channels.createChannel")
        .field("broadcast", !megagroup)
        .field("megagroup", megagroup)
        .field("title", title)
        .field("about", about)
}

#[must_use]
pub fn channels_get_participants(channel: Object, offset: i32, limit: i32) -> Object {
    Object::new("channels.getParticipants")
        .field("channel", channel)
        .field("filter", Object::new("channelParticipantsRecent"))
        .field("offset", offset)
        .field("limit", limit)
        .field("hash", 0i64)
}

#[must_use]
pub fn channels_edit_title(channel: Object, title: &str) -> Object {
    Object::new("channels.editTitle")
        .field("channel", channel)
        .field("title", title)
}

#[must_use]
pub fn channels_read_history(channel: Object, max_id: i32) -> Object {
    Object::new("channels.readHistory")
        .field("channel", channel)
        .field("max_id", max_id)
}

#[must_use]
pub fn channels_invite_to_channel(channel: Object, users: Vec<Object>) -> Object {
    Object::new("channels.inviteToChannel")
        .field("channel", channel)
        .field(
            "users",
            users.into_iter().map(Value::Object).collect::<Vec<_>>(),
        )
}

#[must_use]
pub fn channels_edit_admin(
    channel: Object,
    user: Object,
    admin_rights: Object,
    rank: &str,
) -> Object {
    Object::new("channels.editAdmin")
        .field("channel", channel)
        .field("user_id", user)
        .field("admin_rights", admin_rights)
        .field("rank", rank)
}

#[must_use]
pub fn channels_leave_channel(channel: Object) -> Object {
    Object::new("channels.leaveChannel").field("channel", channel)
}

#[must_use]
pub fn contacts_resolve_username(username: &str) -> Object {
    Object::new("contacts.resolveUsername").field("username", username)
}

#[must_use]
pub fn contacts_resolve_phone(phone: &str) -> Object {
    Object::new("contacts.resolvePhone").field("phone", phone)
}

#[must_use]
pub fn contacts_get_contacts() -> Object {
    Object::new("contacts.getContacts").field("hash", 0i64)
}

#[must_use]
pub fn input_phone_contact(
    client_id: i64,
    phone: &str,
    first_name: &str,
    last_name: &str,
) -> Object {
    Object::new("inputPhoneContact")
        .field("client_id", client_id)
        .field("phone", phone)
        .field("first_name", first_name)
        .field("last_name", last_name)
}

#[must_use]
pub fn contacts_import_contacts(contacts: Vec<Object>) -> Object {
    Object::new("contacts.importContacts").field(
        "contacts",
        contacts.into_iter().map(Value::Object).collect::<Vec<_>>(),
    )
}

#[must_use]
pub fn account_update_profile(
    first_name: Option<&str>,
    last_name: Option<&str>,
    about: Option<&str>,
) -> Object {
    let mut obj = Object::new("account.updateProfile");
    if let Some(v) = first_name {
        obj.set("first_name", v);
    }
    if let Some(v) = last_name {
        obj.set("last_name", v);
    }
    if let Some(v) = about {
        obj.set("about", v);
    }
    obj
}

#[must_use]
pub fn upload_save_file_part(file_id: i64, file_part: i32, bytes: &[u8]) -> Object {
    Object::new("upload.saveFilePart")
        .field("file_id", file_id)
        .field("file_part", file_part)
        .field("bytes", bytes)
}

#[must_use]
pub fn upload_save_big_file_part(file_id: i64, file_part: i32, total: i32, bytes: &[u8]) -> Object {
    Object::new("upload.saveBigFilePart")
        .field("file_id", file_id)
        .field("file_part", file_part)
        .field("file_total_parts", total)
        .field("bytes", bytes)
}

#[must_use]
pub fn input_file_location(
    volume_id: i64,
    local_id: i32,
    secret: i64,
    file_reference: &[u8],
) -> Object {
    Object::new("inputFileLocation")
        .field("volume_id", volume_id)
        .field("local_id", local_id)
        .field("secret", secret)
        .field("file_reference", file_reference)
}

#[must_use]
pub fn input_document_file_location(id: i64, access_hash: i64, file_reference: &[u8]) -> Object {
    Object::new("inputDocumentFileLocation")
        .field("id", id)
        .field("access_hash", access_hash)
        .field("file_reference", file_reference)
        .field("thumb_size", "")
}

#[must_use]
pub fn input_photo_file_location(
    id: i64,
    access_hash: i64,
    file_reference: &[u8],
    thumb_size: &str,
) -> Object {
    Object::new("inputPhotoFileLocation")
        .field("id", id)
        .field("access_hash", access_hash)
        .field("file_reference", file_reference)
        .field("thumb_size", thumb_size)
}

#[must_use]
pub fn upload_get_file(location: Object, offset: i64, limit: i32) -> Object {
    Object::new("upload.getFile")
        .field("location", location)
        .field("offset", offset)
        .field("limit", limit)
}

#[must_use]
pub fn updates_get_state() -> Object {
    Object::new("updates.getState")
}

#[must_use]
pub fn updates_get_difference(pts: i32, date: i32, qts: i32) -> Object {
    Object::new("updates.getDifference")
        .field("pts", pts)
        .field("date", date)
        .field("qts", qts)
}

#[must_use]
pub fn updates_get_channel_difference(channel: Object, pts: i32, limit: i32) -> Object {
    Object::new("updates.getChannelDifference")
        .field("channel", channel)
        .field("filter", Object::new("channelMessagesFilterEmpty"))
        .field("pts", pts)
        .field("limit", limit)
}

#[must_use]
pub fn account_get_password() -> Object {
    Object::new("account.getPassword")
}

#[must_use]
pub fn auth_log_out() -> Object {
    Object::new("auth.logOut")
}

/// Vetor de ids `long`, usado por RPCs administrativas.
#[must_use]
pub fn long_vector(values: Vec<i64>) -> Value {
    vec_long(values)
}
