done: LOGOUT, token forgotten even offline, back to the login screens (account panel, with confirmation); not tried on the real server |

**Goal.** A telemetry-free MAX desktop client in Rust with a gpui-kit UI, at feature parity
with the official Windows client 26.41.0.83760 (`C:\MAX`). The official client is the source of
truth (ADR-002); it is reverse engineered, not ported line by line.

Read first: `DECISIONS.md`, `GLOSSARY.md`, `research/protocol-and-telemetry.md`,
`research/opcodes-desktop.md`, `research/server-config-keys.md`, `../re/README.md`.
Сверка с MAX Web и Maxly KMP, пробелы и приоритеты — `research/parity.md`.

## Decisions (index)

| ADR | Decision |
|---|---|
| 001 | Project in `C:\dev\maxly-gpui`; `C:\MAX` read-only RE target |
| 002 | RE of the official client is the source of truth; PyMax only as a hint, no PyMax code |
| 003 | Present as MAX Desktop for Windows 26.41.0.83760 |
| 004 | (superseded by 005) |
| 005 | No telemetry by default; minimal fixed stream behind `telemetry-minimal`, off |
| 006 | Release split v1 / v2 / v3 as in the feature table; no recommendations |
| 007 | UI: gpui + longbridge/gpui-kit; official QML screens as reference |
| 008 | Random deviceId and device name instead of a hardware fingerprint |
| 009 | SQLCipher database per profile; DB key and login token in the DPAPI-protected store |
| 010 | UI stack pinned: gpui-kit =1.0.0 (официальный GPUI 0.3.0); core on its own tokio runtime |
| 011 | MAX hosts (*.oneme.ru) trust only the Russian Trusted Root CA bundled by the official client |
| 012 | Local diagnostics logs: network, UI, performance and panics; redacted, seven daily files, never uploaded |

## Feature parity table

Evidence: **Q** = QML files embedded in `max.exe` (`re/out/qml_files.txt`, 797 files),
**S** = build source paths (`re/out/srcpaths_*.txt`), **O** = opcodes
(`research/opcodes-desktop.md`), **K** = server config keys (`research/server-config-keys.md`).

Release (ADR-006): **v1** messaging core, **v2** full chat features,
**v3** calls and rare features, **no** = excluded. State: `open`, `claimed by <session> <date>`,
`done`.

### A. Connection and session

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| A1 | TCP/TLS to `api2.oneme.ru:443`, frame codec (ver 11, lz4 from server) | O 6; capture | v1 | done (`max-proto`, `max-transport`); not yet tried against the real server |
| A2 | `SESSION_INIT` with desktop user agent, `deviceId`, `clientSessionId` | O 6; capture | v1 | done: packet (`max-proto`), values (`max-identity`: version table, random deviceId and name, OS version, language, time zone, launch counter); stored per profile (`max-store`) |
| A3 | PING every 30 s `{interactive}`, reconnect, request timeouts | O 1; config `ping_interval` | v1 | ping, timeouts, close detection, backoff done (`max-transport`); reconnect with SESSION_INIT and LOGIN again done (`max-core::Supervisor`) |
| A4 | Failover hosts from server config | K `failover-hosts` | v1 | open |
| A5 | Login sync (chats, contacts, config on `LOGIN`) | O 19, 22 | v1 | LOGIN with saved token and initial sync done (`max-core`); sync markers stay 0 until their update rule is decoded |
| A6 | Server config flags, local feature gates | K (184 keys); O 134 `ConfigChangeData` | v1 | open |
| A7 | Server push events dispatch | O 128-165, 216, 243, 277, 293 (CommonEvent) | v1 | `max_core::events` decodes NOTIF_MESSAGE (new, EDITED, REMOVED), NOTIF_TYPING, NOTIF_MARK, NOTIF_CHAT, MESSAGES_DELETE, MESSAGES_DELETE_RANGE; all applied in the UI, and so are reaction pushes (155, 156). Presence, contacts, folders and calls still delivered raw. NOTIF_MESSAGE layout seen live; the others not yet |
| A8 | Network change handling | S `network_change_notifier` | v1 | open |
| A9 | Upload/download HTTP endpoints, URL refresh | O 80, 82, 87, 88, 203; K `desktop-upload-url-failover`, `photo-url-refresh` | v1 | HTTP client with host-scoped roots (ADR-011) and the desktop User-Agent; photo and file upload and download done (`max_core::media`); URL refresh and failover open |

### B. Account and authorization

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| B1 | QR login (create, poll, login by track) | O 288, 289, 291; Q `QrCodePage` | v1 | done in core and UI (QR drawn from the link, refreshed on expiry); not tried on the real server |
| B2 | Phone + SMS code login | O 17, 18, 23; Q `PhoneNumberPage`, `CodeEnterPage` | v1 | done in core and UI (phone, code, resend, other number, server error text); not tried on the real server; see open question 6 |
| B3 | Two-factor password: login check, restore, hint | O 101, 104, 113, 115; Q `PasswordEnterPage`, `AuthForgotPasswordPage` | v1 | login check done (`check_password`); restore and hint open |
| B4 | Registration: name, avatar presets | O 25; Q `NameEnterPage`, `AvatarPreset*` | v1 | detected (`AuthStep::RegistrationRequired`); flow open |
| B5 | 2FA setup and management (email, hint, password) | O 109-112; Q `SFACreate*`, `SFAConfig*` | v2 | open |
| B6 | Active sessions list and close | O 96, 97; Q `DevicesSettings*` | v1 | list (SESSIONS_INFO) and close all others (SESSIONS_CLOSE, new token kept) done in core and Settings → "Аккаунт и устройства", with confirmation; not tried on the real server |
| B7 | Logout | O 20 | v1 | done: LOGOUT, token forgotten even offline, back to the login screens (Settings → "Аккаунт и устройства", with confirmation); not tried on the real server |
| B8 | Profile delete and cancel | O 116, 199, 200; Q `RemoveProfileDialog`, `CancelProfileDeletePopup` | v2 | open |
| B9 | Multiaccount | K `multiaccount`; Q `AccountsStackView`, `MultiaccountSectionButton` | v3 | open |
| B10 | Callout login (call-based code) | O 294; Q `CalloutPage` | v2 | open |

### C. Chat list, folders, search

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| C1 | Chat list with previews, counters, presence | O 53, 35, 132; Q `ChatListView`, `ChatDelegate`, `PresenceMarker` | v1 | list, last message, unread counter, live reordering on new messages done; avatars (chat `baseIconUrl`, a dialog peer's contact `baseUrl`, loaded as is, initials until then) in the chat list and contacts; presence open |
| C2 | Mark read / unread | O 50, 130; K `readmark-validation-disabled` | v1 | mark read (CHAT_MARK READ_MESSAGE up to the newest incoming message) on open and on new messages; reads on other devices (own NOTIF_MARK) update the unread counter; the other participants' marks (chat `participants`, NOTIF_MARK) show ✓/✓✓ on our messages. Mark unread (right-click the chat → «Пометить непрочитанным», CHAT_MARK `SET_AS_UNREAD`) done; the type string is the other value beside `READ_MESSAGE` (PyMax `ReadAction`), unverified on the real server |
| C3 | Typing indicators (send and show) | O 65, 129; K `typing-send-enabled`; Q `TypingControl` | v1 | done: TYPING_SEND `{chatId, type: "TEXT"}` (type names from `Core::Typing::Interactor::doSend`) at most every 5 s while the composer changes; NOTIF_TYPING shown in the chat header and list for 6 s (both intervals chosen here, not read from the client); not tried on the real server |
| C4 | Search: chats, messages, public, by phone | O 60, 68, 73, 46; Q `SearchPanel`, `SearchByPhoneDialog` | v1 | local search done: chats and loaded messages from the sidebar, result opens the chat (message result scrolls to it); server message search done: «Искать на сервере» runs `SEARCH_CHAT` 68 and a hit loads a history page ending at that message; public search done: «Искать людей и каналы» runs `SEARCH_PUBLIC` 60, a chat hit joins by link and a person hit is added to contacts; search by phone done: «🔍» in Contacts runs `CONTACT_BY_PHONE` 46 and shows the person |
| C5 | Local search | K `local-search-ranker`, `recent-search-enabled` | v2 | open |
| C6 | Folders: list, edit, reorder, delete, filters | O 272-277; K `folder-*`, `choose-default-folder`; Q `SettingsFolders*` | v2 | list and tabs done: `FOLDERS_GET` 272 after login, explicit `include`/`favorites` and the `filters` codes (unread/read, channel/group/dialog/bot, muted/not muted) filter the chat list; edit, reorder, delete and folder notifications 277 open |
| C7 | Archive | K `folder-archive`; Q `ArchiveListView`, `LeadingArchiveBar` | v2 | local archive done: right-click a chat → «В архив», header button lists archived chats and restores them; not persisted across restarts, server `folder-archive` open |
| C8 | Chat personal config (mute, pin chat) | O 61 | v1 | pin and mute from the account `CONFIG` (`ChatSettings.favIndex`, `dontDisturbUntil`; 0 / a time, 0 / -1 or a future time), shown on the row («закреп», «тихо») and changed from the chat's right-click menu; a pinned chat stays above newer ones; a muted chat does not raise a toast. Opcode 61 (`hideNonContactBar`) is still open. Unverified on the real server |
| C9 | Separate chat windows | K `chat-windows`; Q `ChatWindow`, `ChatWindowsManager` | v2 | open |
| C10 | Chat suggestions | O 300; Q `ChatSuggestHeader` | no (recommendations) | open |

### D. Messages

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| D1 | History load and scroll, day dividers, new-messages marker | O 49, 71; Q `HistoryListView`, `NewMessagesPanel` | v1 | first page (40, from now) with day dividers and scroll to the newest done; request values from PyMax, unverified on the real server; paging back (button at the top and scrolling up at the top, `from` = oldest shown) done; new-messages marker open |
| D2 | Send text, formatting, links, mentions | O 64; Q `MessageTextInput`, `AddFormatLinkDialog`, `MentionContactList` | v1 | plain text with pending, sent and failed states done (cid = send time); shown formatting (bold, italic, underline, strike, mono, heading, quote), coloured mentions and links done (http/https/www in the text, a left click opens the browser, a hidden address or one with a login before the host is confirmed first, other schemes are not opened); composing formatting, links and mentions open; unverified on the real server |
| D3 | Edit, delete (for me / for all), delete range | O 66, 67, 140, 142; K `delete-msg-fys-large-chat-disabled` | v1 | edits and deletes from the server shown ("изменено", removed from the history); editing our text (MSG_EDIT, `text` only) and deleting for everyone or for us (MSG_DELETE `forMe`, `failedMessageIds` honoured) done from the right-click menu, deleting through a dialog (for us, or for everyone for ours); incoming messages delete for us only; unverified on the real server; delete range and admin deletes open |
| D4 | Reply, forward, quote navigation | Q `Reply*`, `MessageForwardDialog`; K `reply-navigation-highlight` | v1 | reply done: `link` {type REPLY, messageId} on MSG_SEND, quote shown above the reply (right-click → «Ответить», bar above the composer); forwarded messages shown with the original's text and attachments and "Переслано от …" (`link` FORWARD, `chatName` or the original sender); link types from `core.dll`; sending one forward done (MSG_SEND link FORWARD, picker over chats); multi-forward and quote navigation open; unverified on the real server |
| D5 | Reactions: set, cancel, list, detailed | O 178-181, 155, 156; Q `ReactionPlate`; K `reactions-rank-config` | v1 | chips under a message (emoji and count, ours highlighted); a click puts `MSG_REACTION` (`reactionType` `EMOJI`, `id` the emoji) or takes it off with `MSG_CANCEL_REACTION`; `+` opens the chat's plate (`REACTIONS_SETTINGS_GET_BY_CHAT_ID`) or 👍 ❤️ 🔥 😂 😢 😮 🙏; «кто» asks `MSG_GET_DETAILED_REACTIONS` in dialogs and groups; channels answer that the list is unavailable, so the button is hidden there; pushes 155 and 156 update the chips; reaction type string still unverified |
| D6 | Pinned messages and multipin | O 240-243, 86; K `multipin-*`; Q `PinBar`, `PinnedMessagesPage` | v2 | single pinned message done: `CHAT_INFO.pinnedMessage` shown as a bar under the chat header, «Закрепить/Открепить сообщение» in the message menu sends `CHAT_UPDATE pinMessageId` (0 unpins); multipin and the pinned-messages page open |
| D7 | Delayed (scheduled) messages | O 154; Q `DelayedMessages*` | v2 | open |
| D8 | Silent messages, confirm before send | K `silent-messages`, `confirm-send` | v2 | open |
| D9 | Link previews | O 89 | v1 | a `SHARE` attachment is a card under the message (title, text, site, image; a sensitive image stays hidden until asked); a `max.ru` link with no such attachment is asked with `LINK_INFO` (opcode 89) and shown the same way; web pages are not fetched for `og:` tags; unverified on the real server |
| D10 | Message info, delivery state, message stats (views) | O 74; Q `MessageInfoCapsule`; K `forwarded-post-views` | v2 | open (views reporting: decide, see ADR-005) |
| D11 | Comments under channel posts | O 91; K `comments-*`; Q `Comments*` | v2 | open |
| D12 | Audio/video message transcription | O 202, 293; K `enable-*-transcription`, `retry-transcribe-*` | v2 | audio transcription done: «Расшифровать» on a voice message sends `TRANSCRIBE_MEDIA` 202, the text is shown in the bubble and `NOTIF_TRANSCRIPTION` 293 updates it; video transcription and retry policy open |
| D13 | Multiselect actions, copy restrictions | Q `DelayedMultiselectActionsPanel`, `MessagesActionPanel` | v1 | open |
| D14 | Message search inside a chat | Q `MessagesSearchPanel` | v1 | local loaded-message search in the sidebar (opening a result scrolls to it); server message search open |
| D15 | Text selection, clipboard (HTML) | K `message-text-selection`, `desktop-clipboard-html-enabled` | v1 | copy message text (right-click → «Копировать текст», plain text) done; selection and HTML clipboard open |
| D16 | Spell check | K `spell-check-win`; S `spell_check` | v2 | open |

### E. Attachments and media

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| E1 | Photo send/view, image quality, WebP | O 80; K `image-quality`, `image-width`, `webp-config`, `desktop-webp-conversion` | v1 | view (baseUrl, aspect kept; several photos and videos of one message as an album grid: 2 side by side or stacked, 3 and 4 with a large first item, 5+ in rows chosen to come closest to 400 px, after Telegram's grouped layout; caption wraps at the album width) and send (PHOTO_UPLOAD, multipart, photoToken) done; quality settings, WebP conversion open; upload unverified on the real server |
| E2 | Files send/download, retries, download path | O 87, 88; K `desktop-attachmnets-upload-retries`; Q `FileAttachmentItem` | v1 | send (FILE_UPLOAD, raw body, NOTIF_ATTACH wait) and download to Downloads (FILE_DOWNLOAD) done; retries open; unverified on the real server |
| E3 | Video send and playback (embedded, speed) | O 82, 83; K `desktop-embed-video`, `video-speed`, `oneme-media-player` | v1 | preview in the history: `VIDEO` attach `thumbnail`, size, `duration` (ms, from PyMax) with ▶ and the length; playback done: a click opens the in-app player, `VIDEO_PLAY` 83 returns the progressive MP4 (720p first), FFmpeg decodes RGBA frames and stereo PCM, with play/pause, seeking, mute, Esc/Space/←/→/M and download progress; the LGPL FFmpeg executable is shipped as a separate program next to the client; video sending and speed control open |
| E4 | Voice messages play and record, waveform | O 301; K `audio-msg-send-enabled`; Q `AudioAttachmentDelegate`, `InputAudioRecorderPanel` | v1 (play), v2 (record) | play done: `AUDIO` attachment parsed, `AUDIO_PLAY` 301 resolved to mp3/m4a/opus, downloaded and played with rodio; send a voice file done (`VIDEO_UPLOAD` type 2/uploader 1, `AUDIO` token+duration+wave); microphone recording and waveform drawing open |
| E5 | Video messages (circles) play and record | Q `VideoMessage*`, `InputVideoRecorderPanel`; K `ov-media-send-enabled` | v2 | open |
| E6 | Fullscreen gallery | Q `FullscreenGalleryWindow`; S `fsg_gallery` | v1 | photos: a click on a loaded photo opens a full-window viewer over the app with every loaded photo of the chat (arrows, ← →), zoom (buttons, wheel, + −, 0 to fit; 25%–1000% of the fitted size; drag when larger than the screen), quarter turns (button, R; pixels turned in memory, works for every format GPUI decodes), saving the loaded file to Downloads (button, Ctrl+S), closing (✕, Esc, a click on the backdrop); saving the original size and the shared photo/video gallery open |
| E7 | Media editor (photo, video) | Q `FullscreenMediaEditorWindow`, `MeMediaEditor*`; K `edit-media-*` | v3 | open |
| E8 | Stickers, sticker sets, favorites, suggest | O 26-29, 259, 261; Q `StickersView`, `EmojiStickerPicker` | v1 (view, send), v2 (manage) | stickers shown as images; a sticker picker loads `FAVORITE_STICKER`/`STICKER` sections, `STICKER_SET` sets and `STICKER` images, and sends `STICKER` `stickerId`; favourites management and suggest open |
| E9 | Emoji, animoji (Lottie/thorvg) | Q `MeAnimojis*`, `EmojiView`; K `desktop-thorvg-enable`; S `lottie_player` | v1 (emoji), v2 (animoji) | an `ANIMOJI` element with `animojiLottieUrl` is drawn by ThorVG in place of those characters; in a dialog, saved chat or group the composer has a 😊 picker (plain emoji plus animated ones loaded the way Komet does: `ASSETS_UPDATE` `type=ANIMOJI_SET` `sync=0`, set ids from `sections[].animojiSetIds`, faces from `animojiIds` or `animojis`, then `ASSETS_GET_BY_IDS` `type=ANIMOJI`) and a chosen animated emoji is sent as an `ANIMOJI` element and plays in the picker and in the message; channels have no picker; unverified on the real server |
| E10 | Location bubble (static map) | Q `GeoPositionBubbleContent`; `static-maps.yandex.ru` | v2 | open (map provider: decide) |
| E11 | Contact share | Q `ContactBubbleContent`; K `contact-share-enabled` | v2 | open |
| E12 | Chat media, files, audio, links tabs | O 51; Q `ChatMediaPage`, `ChatFilesPage`, `ChatAudioMessagesPage`, `ChatSharesPage` | v1 | open |
| E13 | Send from cache, media proxy | K `media-send-from-cache`, `media-proxy-enabled` | v2 | open |

### F. Groups and channels

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| F1 | Create group/channel | Q `NewChatDialog`, `SidebarChannelCreatePrivacyPanel` | v2 | create a group with a title («+» in Chats, `MSG_SEND` with a `CONTROL` `new` attachment); members are added from the profile; channels, photo and privacy open |
| F2 | Members: list, add, remove, update | O 59, 77; Q `ChatParticipantsPage`, `AddParticipantsPage` | v2 | first 50 members loaded; add from known contacts and remove from the profile panel (`CHAT_MEMBERS_UPDATE` `add`/`remove`, list reloads after); search, paging, admin actions and join requests open |
| F3 | Admins and permissions | Q `AdminPermissionsPage`, `ChatPermissionsPage`, `ChannelPermissionsPage` | v2 | add/remove admin done from the member list (`CHAT_MEMBERS_UPDATE` type `ADMIN`, full mask 2047); per-permission editing and an admin list open |
| F4 | Invite links: list, create, delete; join by link | O 221-223, 56, 57; Q `SidebarInviteByLinkPage` | v2 | done: profile panel lists `CHAT_LINKS_LIST` 221, creates `CHAT_LINK_CREATE` 222 and deletes `CHAT_LINK_DELETE` 223 with `ChatId` type 1/2; joining by a public or invite link works from public search (`CHAT_JOIN` 57) |
| F5 | Join requests | Q `JoinRequestsPage`, `PinnedChannelJoinRequest` | v2 | open |
| F6 | Leave, delete, clear chat | O 52, 58 | v1 | leave a group or channel (`CHAT_LEAVE`) and delete a dialog for us (`CHAT_DELETE` `forAll` false) from the chat's right-click menu, with confirmation; the row leaves the list. Clear history open. Unverified on the real server |
| F7 | Chat/channel info and settings sidebar | O 48, 55; Q `Sidebar*` | v1 (view), v2 (edit) | view: header photo and count; panel with photo, title, count, description, link (copy), and the first 50 group/channel members loaded with `CHAT_MEMBERS`; renaming a group/channel (`CHAT_UPDATE` `theme`), adding contacts and removing members (`CHAT_MEMBERS_UPDATE`) done in the panel; admins, settings and photos open |
| F8 | Reactions settings per chat | O 257, 258; Q `ReactionsSettings*` | v2 | open |
| F9 | Chat themes | Q `ChatThemeButton`; S `chat_theme` | v3 | open |
| F10 | Common chats | O 198; Q `CommonChatsPage` | v2 | open |
| F11 | External chat restrictions | O 204 | v2 | open |
| F12 | Channel recommendations | K `channel-recommendations*`; Q `ChannelRecommendations*` | no (recommendations) | open |
| F13 | Livestreams | O 62; K `live-streams`; Q `LiveStream` | v3 | open |
| F14 | P2G blacklist, comments blacklist | K `blacklist`; Q `P2GBlacklist*`, `CommentsBlacklist*` | v2 | open |

### G. Contacts

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| G1 | Contact list, info, presence | O 32, 35, 36; Q `ContactListView` | v1 | contacts section on the navigation rail: everyone the client knows a name for, card with "Написать" when a dialog is in the chat list; full contact list sync and presence open |
| G2 | Add (create), update, rename | O 34, 41; Q `CreateContactDialog`; K `contact-add-bottom-sheet` | v1 | rename done: «Переименовать» on the contact card, `CONTACT_UPDATE` action `UPDATE`; add by phone done: «+» in Contacts, `CONTACT_CREATE` 41; block/unblock done: button on the card, `CONTACT_UPDATE` `BLOCK`/`UNBLOCK`, blocked list from `CONTACT_LIST`; other updates open |
| G3 | Contact photos | O 39, 43 | v2 | open |
| G4 | Block / unblock, blocked list | Q `SettingsPrivacyBlockedContactsList`, `BlockedPlaceholder` | v1 | block/unblock done on the contact card (`CONTACT_UPDATE` `BLOCK`/`UNBLOCK`); blocked ids are fetched with `CONTACT_LIST` and shown on the card; a separate blocked-contacts screen is open |
| G5 | Unknown-contact warnings | K `enable-unknown-contact-bottom-sheet`; Q `NonContactPlaceholder` | v2 | open |

### H. Profile and settings

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| H1 | Own profile edit, avatar | O 16; Q `SettingsUserProfile*`, `SettingsNewAvatar` | v1 | open |
| H2 | Avatar creator | Q `AvatarCreatorComponent_*` | v3 | open |
| H3 | Privacy settings | Q `SettingsPrivacy*`, `PrivacySettingsPage` | v1 | open |
| H4 | Notification settings | K `notification-settings`, `notification-in-call-setting` | v1 | Settings → «Уведомления»: notifications on/off, message text in them on/off, close to tray on/off (local, `ui.txt`); per-chat and server-side settings open |
| H5 | Appearance: theme, fonts, font size | K `font-size-slider`, `glass-enabled`; Q `SettingsAppearance`, `SettingsFonts` | v1 | theme (system, light, dark; system follows Windows) and font size (14–18) in Settings → "Оформление", kept locally in `ui.txt`; fonts open |
| H6 | Data and memory (cache, download path) | Q `DataAndMemorySettings`, `SettingsDownloadPathButton` | v1 | Settings → "Данные и память" shows the download folder (open button), the profile folder and the settings file; choosing the download path and cache management open |
| H7 | Keyboard shortcuts | Q `SettingsShortcuts`; S `shortcuts` | v2 | open |
| H8 | Language | Q `LanguageMenuButton`; S `app_locale` | v1 | open |
| H9 | Mini-app permissions | Q `SettingsPrivacyMiniApp*` | v2 | open |
| H10 | About, FAQ, support bot | Q `SettingsAbout`, `SettingsFaq` | v1 | Settings → "О программе": version and what the client does not send; FAQ and support bot open |
| H11 | ESIA (Gosuslugi) verification cell | Q `EsiaVerifySettingsCell` | v3 | open (needs RE) |

### I. Bots and mini-apps

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| I1 | Bot commands, bot info | O 144, 145; Q `BotCommandList`, `BotPlate` | v1 | open |
| I2 | Inline and reply keyboards, callbacks | O 118; S `keyboards` | v1 | open |
| I3 | Mini-apps (WebView), init data, phone hash | O 160, 106; K `webapp-*`; Q `WebViewWindowModule_*` | v2 (gpui-webview) | open |

### J. Stories

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| J1 | View stories (list, by owner, mark, react) | O 208-210, 213, 214, 216, 219, 220; Q `FsgStoryModule_*`, `StoriesListView` | v2 | open |
| J2 | Publish, edit, delete, stats | O 211, 212, 217, 218; K `stories-publish` | v3 | open |

### K. Polls

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| K1 | View and vote, voters, updates | O 304-306; Q `MePollsModule_*` | v2 | open |
| K2 | Create poll | Q `PollCreatePage` | v2 | open |

### L. Calls (separate track)

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| L1 | Calls history, call links | O 163-165, 84; Q `CallsListView`, `CallLinkCell` | v3 | open |
| L2 | P2P and group calls (audio, video, screen share, hold) | O 76-79, 158, 166; K `calls-*`, `call*`, `p2p-*`, `p2g-*`, `gc*`; `max-service.exe`, `libcall-service.dll`, `calls.okcdn.ru` | v3 | open (needs RE of the OK calls SDK) |
| L3 | Incoming call card, vestibule, post-call rating | Q `IncomingCallModule_*`, `CallVestibuleModule_*`, `PostCallModule_*` | v3 | open |

### M. Desktop integration

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| M1 | System notifications, unread badge | S `notifications`; Q `NotificationsModule_*` | v1 | Windows toasts through GPUI (`set_app_identity` "maxly-gpui.desktop", which registers the AUMID under HKCU on the first toast); Linux uses the same GPUI call over the freedesktop notification spec. A toast is raised for an incoming message unless that chat is open in the focused, visible window; one toast per chat (tag `chat:<id>`), a click shows the window and opens the chat; silent on Windows (GPUI sets `audio silent`). Unread total in the window title "(N) maxly-gpui", the tray tooltip and a red dot on the tray icon; taskbar overlay badge open; a muted chat (C8) does not raise a toast, and its unread count still adds to the badge |
| M2 | Tray icon | Q `TrayIcon` | v1 | done: `tray-icon` icon drawn in code (blue disc, white bubble, red dot when unread), left click shows the window, menu «Открыть maxly-gpui» / «Выйти»; closing the window hides it to the tray (setting, on by default). Windows hides the HWND through `winsafe` (GPUI cannot hide a window there). Linux minimizes and raises the GPUI window and speaks StatusNotifier (`ksni`), so Arch does not need `libappindicator`. No unsafe code of ours |
| M3 | Single instance, `max://` deep links, local pipe | config `single_instance_id`, `internal_url_scheme`, `local_server_pipe_name` | v1 | single instance done: Windows named pipe `\\.\pipe\maxly-gpui-<user>-<fnv hash>` (first instance only; tokio refuses remote clients); Linux socket `$XDG_RUNTIME_DIR/maxly-gpui.sock`. A second start, before it connects to the server, asks the first to show its window and exits; the demo skips it; `max://` links open |
| M4 | Drag and drop, paste files | Q `HistoryDropArea` | v1 | open |
| M5 | Window state, title bar | S `window_state` | v1 | open |
| M6 | Local diagnostics: rolling log, panic hook, slow frames, startup timing | S `diagnostics`; ADR-012 | v1 | done 2026-12-07: `tracing` to seven daily files under `logs`; `net`, `ui`, `perf`, `panic`; `MAXLY_LOG` / `--log-level`; Settings → Data opens the folder; no message text, names, phones, tokens or URL paths; `--trace` stays the separate protocol trace |

### N. Organizations and safety

| # | Feature | Evidence | Release | State |
|---|---|---|---|---|
| N1 | Organization info, placeholders | O 256, 308; K `org-info-cache-ttl`, `organization-placeholder` | v2 | open |
| N2 | Dangerous link and file warnings | K `warning-links`; S `unsafe_*` | v1 | open |
| N3 | Complaints | O 161, 162 | v2 | open |
| N4 | User restriction notices | Q `UserRestrictionNotifierBasePopup` | v1 | open |

### Excluded (ADR-005 and privacy)

| Feature | Evidence | Why |
|---|---|---|
| Statistics, NAV/PERF events (`LOG`) | O 5; S `statistic/*` | ADR-005 |
| Calls statistics | S `calls_statistic*` | ADR-005 |
| Tracer SDK, crash dumps, crash-free reports | `tracernative.dll`, `crashpad_handler.exe` | ADR-005 |
| Log upload, `user-debug-report` | config `logs_sending_*`; K `user-debug-report` | ADR-005 |
| Health check on `r-push.org` | config `api_fallback_url` | ADR-005 (third party) |
| Auto-update (WinSparkle, `download2.max.ru`) | `WinSparkle.dll`, K `update-*` | ADR-005 |
| A/B experiment events | K `ab-status`; S `ab_event` | ADR-005 |
| Dev toggles, design-system demo | K `dev-toggles-enabled`; Q `SettingsDev`, `SettingsDesignSystem` | internal |

## Units (Rust)

| Unit | Covers | Wave | State |
|---|---|---|---|
| `max-proto` | frame codec, lz4, msgpack, opcode enum, packet types | 1 | done 2026-11-19: 30 tests (unit + capture headers), clippy -D warnings, fmt, no unsafe |
| `max-transport` | TLS socket, seq/response matching, ping, reconnect, failover | 1 | done 2026-11-19: 15 tests (fake server over duplex, local TLS with rcgen), 5 stable runs, clippy -D warnings, fmt, no unsafe; reconnect loop and failover hosts left to `max-core` |
| `max-identity` | user agent, device id, version table | 1 | done 2026-11-19: 12 tests, clippy -D warnings, fmt, no unsafe, no hardware probing (ADR-008) |
| `max-store` | encrypted local DB, token in OS keystore | 2 | done 2026-11-19: SQLCipher 4.20 (vendored OpenSSL), key and token in Credential Manager (DPAPI) or, on Linux, the Secret Service (ADR-009 amendment 2026-11-21), profile with Identity and launch counter; 9 tests + 1 OS store test (run once, cleaned up); chat and message tables come with `max-core` |
| `max-core` | session, auth flows, sync, event dispatch, server config | 2 | done 2026-11-19: Session (SESSION_INIT, QR, SMS, 2FA password, LOGIN), Supervisor (reconnect, re-login), 6 flow tests on a scripted server; typed push dispatch, sync markers, logout open |
| `max-media` | uploads/downloads, image/video/audio decode, Lottie | 3 | open |
| `app` | gpui-kit UI, desktop integration | 3 | started 2026-11-19: window, QR, phone and code, 2FA password, chat list from LOGIN (local times), `--demo` and `--demo-walk` without network; message history (first page) and sending text done 2026-11-20; attachments and paging done; 2026-11-21: navigation rail (chats, calls, contacts, settings), settings pages (account and devices, appearance, data, about), right-click message menu (reply, copy, edit, delete with a confirmation dialog) |

## Open questions

1. ~~Release split~~ accepted: ADR-006.
2. Channel view counts (D10) and stories marks: report or not (they are visible to authors)?
3. Map provider for location bubbles (E10): Yandex static maps as the official client, or none.
4. ~~Platforms after Windows~~ Linux, including Arch, is in (2026-11-21): Secret Service, a per-user socket, StatusNotifier tray, `packaging/arch`. macOS is still open. ~~storage encryption~~ accepted: ADR-009.
5. Where Tracer sends from (not through OpenSSL in the pre-login capture).
6. Phone login with the desktop identity: the official desktop client offers it (`PhoneNumberPage`, `CodeEnterPage`, `CalloutPage`), so the server should accept it, possibly sending the code to the MAX app instead of SMS. If a test account shows the server refusing it for desktops, consider presenting as the Android client for login only; that needs RE of the Android APK (user agent, protocol version 10, opcodes) and a new ADR, since it contradicts ADR-003.
   **Live check (test account):** the server accepts the desktop identity: `AUTH_REQUEST` START_AUTH sends the code (`requestMaxDuration` and `altActionDuration` are in ms). `AUTH` CHECK_CODE then answered `error.profile.active.session.no2fa` ("login restricted, set up 2FA"): an account with an active session elsewhere and no cloud password cannot log in a new device by code. The string is in `core.dll`, so the official client meets it too. By its name this is an account policy, not a refusal of desktops; QR login, or a 2FA password set on the phone, should get past it (not checked yet).

## Out of scope

- Porting PyMax code (ADR-002).
- MAX-ROOMS (`DESKTOP_ROOMS`) variant.
