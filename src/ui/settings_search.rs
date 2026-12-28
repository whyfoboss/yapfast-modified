//! Title-only Unicode settings search index for the Settings sidebar.
//!
//! Strictly indexes setting titles and section titles (never descriptions) so
//! queries like Cyrillic `"показывать"` match exact setting names without
//! description noise. Every setting entry carries a stable jump key matching
//! `SettingsAnchor` / `SettingsSwitch` in `ui/settings.slint`.

use yapfast_ui::SettingsSearchHit;

struct SectionMeta {
    id: i32,
    en: &'static str,
    ru: &'static str,
    discord_only: bool,
}

struct SettingEntry {
    key: &'static str,
    section: i32,
    en: &'static str,
    ru: &'static str,
    discord_only: bool,
}

const SECTIONS: &[SectionMeta] = &[
    SectionMeta {
        id: 0,
        en: "My Account",
        ru: "Моя учётная запись",
        discord_only: false,
    },
    SectionMeta {
        id: 1,
        en: "Voice & Video",
        ru: "Голос и видео",
        discord_only: false,
    },
    SectionMeta {
        id: 2,
        en: "Messages",
        ru: "Сообщения",
        discord_only: false,
    },
    SectionMeta {
        id: 3,
        en: "Notifications",
        ru: "Уведомления",
        discord_only: false,
    },
    SectionMeta {
        id: 4,
        en: "Discord",
        ru: "Discord",
        discord_only: true,
    },
    SectionMeta {
        id: 5,
        en: "Sounds",
        ru: "Звуки",
        discord_only: false,
    },
    SectionMeta {
        id: 6,
        en: "Advanced",
        ru: "Расширенные",
        discord_only: false,
    },
    SectionMeta {
        id: 7,
        en: "Appearance",
        ru: "Внешний вид",
        discord_only: false,
    },
    SectionMeta {
        id: 8,
        en: "Game Activity",
        ru: "Игровая активность",
        discord_only: false,
    },
    SectionMeta {
        id: 9,
        en: "Plugins",
        ru: "Плагины",
        discord_only: false,
    },
    SectionMeta {
        id: 10,
        en: "Keybinds",
        ru: "Горячие клавиши",
        discord_only: false,
    },
    SectionMeta {
        id: 11,
        en: "About",
        ru: "О программе",
        discord_only: false,
    },
    SectionMeta {
        id: 12,
        en: "Accessibility",
        ru: "Доступность",
        discord_only: false,
    },
];

/// Every individual setting title (never descriptions) in `ui/settings.slint`.
const ENTRIES: &[SettingEntry] = &[
    // 0 — My Account
    SettingEntry {
        key: "account.edit-profile",
        section: 0,
        en: "Edit user profile",
        ru: "Редактировать профиль",
        discord_only: true,
    },
    SettingEntry {
        key: "account.password-auth",
        section: 0,
        en: "Password and Authentication",
        ru: "Пароль и аутентификация",
        discord_only: true,
    },
    SettingEntry {
        key: "account.change-password",
        section: 0,
        en: "Change password",
        ru: "Изменить пароль",
        discord_only: true,
    },
    SettingEntry {
        key: "account.backup-codes",
        section: 0,
        en: "View backup codes",
        ru: "Резервные коды",
        discord_only: true,
    },
    SettingEntry {
        key: "account.removal",
        section: 0,
        en: "Account removal",
        ru: "Удаление учётной записи",
        discord_only: true,
    },
    SettingEntry {
        key: "account.disable",
        section: 0,
        en: "Disable account",
        ru: "Отключить учётную запись",
        discord_only: true,
    },
    SettingEntry {
        key: "account.delete",
        section: 0,
        en: "Delete account",
        ru: "Удалить учётную запись",
        discord_only: true,
    },
    SettingEntry {
        key: "account.manage-accounts",
        section: 0,
        en: "Manage Accounts",
        ru: "Аккаунты",
        discord_only: false,
    },
    // 1 — Voice & Video
    SettingEntry {
        key: "voice.microphone",
        section: 1,
        en: "Microphone",
        ru: "Микрофон",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.speakers",
        section: 1,
        en: "Speakers",
        ru: "Динамики",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.mic-test",
        section: 1,
        en: "Mic test",
        ru: "Проверка микрофона",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.camera",
        section: 1,
        en: "Camera",
        ru: "Камера",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.unmute-on-join",
        section: 1,
        en: "Turn on your microphone when you join a call",
        ru: "Включать микрофон при входе в звонок",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.level-voice",
        section: 1,
        en: "Even out your voice",
        ru: "Выравнивать громкость голоса",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.screen-share",
        section: 1,
        en: "Screen share",
        ru: "Демонстрация экрана",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.hide-stream-preview",
        section: 1,
        en: "Hide my stream preview",
        ru: "Скрыть предпросмотр моего стрима",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.noise-suppression",
        section: 1,
        en: "Noise suppression in Discord calls",
        ru: "Шумоподавление в звонках Discord",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.noise-strength",
        section: 1,
        en: "Noise suppression strength",
        ru: "Сила шумоподавления",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.soundboard-volume",
        section: 1,
        en: "Soundboard volume",
        ru: "Громкость звуковой панели",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.entrance-sounds",
        section: 1,
        en: "Entrance sounds",
        ru: "Звуки при входе",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.dereverb",
        section: 1,
        en: "Take out your room's echo in Discord calls",
        ru: "Подавлять эхо комнаты в звонках Discord",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.input-mode",
        section: 1,
        en: "Input mode",
        ru: "Режим ввода",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.ptt-keybind",
        section: 1,
        en: "Push to talk keybind",
        ru: "Клавиша рации",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.ptt-delay",
        section: 1,
        en: "Push to talk release delay",
        ru: "Задержка отпускания рации",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.ptt-sounds",
        section: 1,
        en: "Push-to-Talk activation sounds",
        ru: "Звуки нажатия/отпускания рации",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.attenuation",
        section: 1,
        en: "Attenuation",
        ru: "Приглушение (Attenuation)",
        discord_only: true,
    },
    SettingEntry {
        key: "voice.overlay",
        section: 1,
        en: "Enable borderless voice overlay",
        ru: "Включить голосовой оверлей поверх окон",
        discord_only: false,
    },
    SettingEntry {
        key: "voice.input-sensitivity",
        section: 1,
        en: "Input sensitivity in Discord calls",
        ru: "Чувствительность ввода в Discord",
        discord_only: true,
    },
    // 2 — Messages
    SettingEntry {
        key: "messages.text-size",
        section: 2,
        en: "Text size",
        ru: "Размер текста",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.clock",
        section: 2,
        en: "Clock",
        ru: "Формат времени",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.show-seconds",
        section: 2,
        en: "Show seconds",
        ru: "Показывать секунды",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.date-format",
        section: 2,
        en: "Date format",
        ru: "Формат даты",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.link-previews",
        section: 2,
        en: "Show link previews",
        ru: "Предпросмотр ссылок",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.collapse-long",
        section: 2,
        en: "Collapse long messages",
        ru: "Сворачивать длинные сообщения",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.boost-gems",
        section: 2,
        en: "Show boost gems",
        ru: "Значки буста сервера",
        discord_only: true,
    },
    SettingEntry {
        key: "messages.reply-ping",
        section: 2,
        en: "Mention people you reply to",
        ru: "Упоминать при ответе",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.strip-tracking",
        section: 2,
        en: "Remove tracking from links you send",
        ru: "Очищать метки отслеживания в ссылках",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.peek-channels",
        section: 2,
        en: "Peek at channels",
        ru: "Предпросмотр каналов по Alt",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.dm-search-switcher",
        section: 2,
        en: "Search DMs with the quick switcher",
        ru: "Искать ЛС через быстрый переход",
        discord_only: false,
    },
    SettingEntry {
        key: "messages.upload-compression",
        section: 2,
        en: "Auto-compress oversized uploads",
        ru: "Автосжатие больших файлов",
        discord_only: false,
    },
    // 3 — Notifications
    SettingEntry {
        key: "notifications.desktop",
        section: 3,
        en: "Show desktop notifications",
        ru: "Системные уведомления",
        discord_only: false,
    },
    SettingEntry {
        key: "notifications.message-text",
        section: 3,
        en: "Show what messages say",
        ru: "Показывать текст сообщений",
        discord_only: false,
    },
    SettingEntry {
        key: "notifications.flash-taskbar",
        section: 3,
        en: "Flash the taskbar",
        ru: "Мигать иконкой на панели задач",
        discord_only: false,
    },
    SettingEntry {
        key: "notifications.taskbar-badge",
        section: 3,
        en: "Show unread badge on taskbar icon",
        ru: "Показывать счётчик непрочитанных на иконке панели задач",
        discord_only: false,
    },
    // 4 — Discord
    SettingEntry {
        key: "discord.unlink",
        section: 4,
        en: "Unlink Discord",
        ru: "Отвязать Discord",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.sync-reads",
        section: 4,
        en: "Mark messages read on Discord",
        ru: "Отмечать прочитанным в Discord",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.show-idle",
        section: 4,
        en: "Show me as idle when I'm away",
        ru: "Ставить статус «Не активен» при бездействии",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.hide-blocked",
        section: 4,
        en: "Hide messages from people you blocked",
        ru: "Скрывать сообщения заблокированных пользователей",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.show-blocked",
        section: 4,
        en: "Show all messages from people you blocked",
        ru: "Показывать все сообщения заблокированных пользователей",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.hide-voice-activity",
        section: 4,
        en: "Hide server voice activity",
        ru: "Скрывать голосовую активность на серверах",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.streamer-mode",
        section: 4,
        en: "Enable Streamer Mode",
        ru: "Включить режим стримера",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.streamer-auto-obs",
        section: 4,
        en: "Automatically enable when OBS or screen share is active",
        ru: "Автоматически включать при запуске OBS или демки",
        discord_only: true,
    },
    SettingEntry {
        key: "discord.blocked-accounts",
        section: 4,
        en: "Blocked accounts",
        ru: "Заблокированные аккаунты",
        discord_only: true,
    },
    // 5 — Sounds
    SettingEntry {
        key: "sounds.sound-set",
        section: 5,
        en: "Sound set",
        ru: "Набор звуков",
        discord_only: false,
    },
    SettingEntry {
        key: "sounds.adjust-each",
        section: 5,
        en: "Adjust each sound",
        ru: "Громкость каждого звука",
        discord_only: false,
    },
    SettingEntry {
        key: "sounds.custom-set",
        section: 5,
        en: "Custom sound set",
        ru: "Свой набор звуков",
        discord_only: false,
    },
    SettingEntry {
        key: "sounds.use-custom-set",
        section: 5,
        en: "Use custom sound set",
        ru: "Использовать свой набор звуков",
        discord_only: false,
    },
    // 6 — Advanced
    SettingEntry {
        key: "advanced.autostart",
        section: 6,
        en: "Automatically open Yapfast when your computer starts up",
        ru: "Автоматически открывать Yapfast при запуске компьютера",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.start-minimized",
        section: 6,
        en: "Start Yapfast minimized",
        ru: "Запускать Yapfast свёрнутым",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.discord-links",
        section: 6,
        en: "Open Discord links in Yapfast",
        ru: "Открывать ссылки Discord в Yapfast",
        discord_only: true,
    },
    SettingEntry {
        key: "advanced.close-to-tray",
        section: 6,
        en: "Close to tray",
        ru: "Сворачивать в трей при закрытии",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.multiple-windows",
        section: 6,
        en: "Allow multiple windows",
        ru: "Разрешить несколько окон",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.gpu-rendering",
        section: 6,
        en: "Render with the GPU",
        ru: "Аппаратное ускорение (GPU)",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.gpu-encoding",
        section: 6,
        en: "Encode streams with the GPU",
        ru: "Кодировать трансляции на GPU",
        discord_only: true,
    },
    SettingEntry {
        key: "advanced.enhanced-preview",
        section: 6,
        en: "Enhanced live preview quality",
        ru: "Повышенное качество локального предпросмотра",
        discord_only: true,
    },
    SettingEntry {
        key: "advanced.stream-stats",
        section: 6,
        en: "Show stream stats overlay",
        ru: "Показывать статистику стрима",
        discord_only: true,
    },
    SettingEntry {
        key: "advanced.developer-mode",
        section: 6,
        en: "Developer Mode",
        ru: "Режим разработчика",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.network",
        section: 6,
        en: "Network",
        ru: "Сеть",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.discord-bypass",
        section: 6,
        en: "Discord block bypass",
        ru: "Обход блокировок Discord",
        discord_only: true,
    },
    SettingEntry {
        key: "advanced.udp-prime",
        section: 6,
        en: "Send packets before joining a call",
        ru: "Отправлять пакеты перед подключением к звонку",
        discord_only: false,
    },
    SettingEntry {
        key: "advanced.proxy",
        section: 6,
        en: "Proxy",
        ru: "Прокси",
        discord_only: false,
    },
    // 7 — Appearance
    SettingEntry {
        key: "appearance.colour-palette",
        section: 7,
        en: "Colour palette",
        ru: "Цветовая палитра",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.interface-font",
        section: 7,
        en: "Interface font",
        ru: "Шрифт интерфейса",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.system-title-bar",
        section: 7,
        en: "Use the system title bar",
        ru: "Системный заголовок окна",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.language",
        section: 7,
        en: "Language",
        ru: "Язык",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.profile-effects",
        section: 7,
        en: "Play profile effects",
        ru: "Эффекты профилей",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.avatar-decorations",
        section: 7,
        en: "Show avatar decorations",
        ru: "Украшения аватаров",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.nameplates",
        section: 7,
        en: "Show nameplates",
        ru: "Показывать плашки профиля",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.animate-decorations",
        section: 7,
        en: "Animate decorations and nameplates",
        ru: "Анимировать украшения и плашки",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.name-styles",
        section: 7,
        en: "Show name styles",
        ru: "Стили отображаемых имён",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.server-tags",
        section: 7,
        en: "Show server tags",
        ru: "Показывать теги серверов",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.profile-frames",
        section: 7,
        en: "Show profile frames",
        ru: "Показывать рамки профиля",
        discord_only: true,
    },
    SettingEntry {
        key: "appearance.app-icon",
        section: 7,
        en: "Application icon",
        ru: "Иконка приложения",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.tray-uses-app-icon",
        section: 7,
        en: "Use app icon in system tray",
        ru: "Та же иконка в системном трее",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.import-share",
        section: 7,
        en: "Import & Share",
        ru: "Импорт и обмен",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.compact-density",
        section: 7,
        en: "Compact density",
        ru: "Компактная плотность",
        discord_only: false,
    },
    SettingEntry {
        key: "appearance.show-dividers",
        section: 7,
        en: "Show dividers",
        ru: "Показывать разделители",
        discord_only: false,
    },
    // 8 — Game Activity
    SettingEntry {
        key: "game.share-game",
        section: 8,
        en: "Share the game you play",
        ru: "Показывать текущую игру",
        discord_only: false,
    },
    SettingEntry {
        key: "game.priority",
        section: 8,
        en: "Activity priority",
        ru: "Приоритет активности",
        discord_only: false,
    },
    SettingEntry {
        key: "game.custom-activity",
        section: 8,
        en: "Custom activity",
        ru: "Своя активность",
        discord_only: false,
    },
    SettingEntry {
        key: "game.enable-custom",
        section: 8,
        en: "Enable custom activity",
        ru: "Включить свою активность",
        discord_only: false,
    },
    SettingEntry {
        key: "game.show-elapsed",
        section: 8,
        en: "Show elapsed time",
        ru: "Показывать прошедшее время",
        discord_only: false,
    },
    SettingEntry {
        key: "music.compact-dock",
        section: 8,
        en: "Show compact music player in all themes",
        ru: "Компактный музыкальный плеер во всех темах",
        discord_only: false,
    },
    // 9 — Plugins
    SettingEntry {
        key: "plugins.better-animations",
        section: 9,
        en: "Better Animations",
        ru: "Расширенные анимации",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.high-fps",
        section: 9,
        en: "High-FPS / Ultra-Smooth Animations",
        ru: "Высокий FPS / плавные анимации",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.read-all-notifications",
        section: 9,
        en: "Read All Notifications Button",
        ru: "Кнопка «Прочитать все уведомления»",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors",
        section: 9,
        en: "Role colours everywhere",
        ru: "Цвета ролей во всём интерфейсе",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-messages",
        section: 9,
        en: "Role colours: Messages & notices",
        ru: "Цвета ролей: Сообщения и уведомления",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-replies",
        section: 9,
        en: "Role colours: Replies",
        ru: "Цвета ролей: Превью ответов (реплаи)",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-mentions",
        section: 9,
        en: "Role colours: Mentions & topics",
        ru: "Цвета ролей: Упоминания и темы каналов",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-autocomplete",
        section: 9,
        en: "Role colours: Mention autocomplete",
        ru: "Цвета ролей: Подсказки @ в поле ввода",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-members",
        section: 9,
        en: "Role colours: Member list",
        ru: "Цвета ролей: Список участников",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-activity",
        section: 9,
        en: "Role colours: Activity cards",
        ru: "Цвета ролей: Карточки активности",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-voice-sidebar",
        section: 9,
        en: "Role colours: Voice sidebar",
        ru: "Цвета ролей: Голосовые каналы в сайдбаре",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-voice-call",
        section: 9,
        en: "Role colours: Active voice call",
        ru: "Цвета ролей: Активный голосовой звонок",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-voice-stage",
        section: 9,
        en: "Role colours: Voice stage & stream tiles",
        ru: "Цвета ролей: Сцена звонка и плитки стримов",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-profiles",
        section: 9,
        en: "Role colours: Profiles",
        ru: "Цвета ролей: Карточки профилей",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-search-pins",
        section: 9,
        en: "Role colours: Search, pins & peek",
        ru: "Цвета ролей: Поиск, закреплённые и предпросмотр",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-threads-forums",
        section: 9,
        en: "Role colours: Threads & forums",
        ru: "Цвета ролей: Ветки и форумы",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-typing",
        section: 9,
        en: "Role colours: Typing indicator",
        ru: "Цвета ролей: Индикатор набора текста",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.role-colors-gradients",
        section: 9,
        en: "Role colours: Role gradients",
        ru: "Цвета ролей: Градиенты ролей",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.message-logger",
        section: 9,
        en: "Message logger",
        ru: "Журнал сообщений",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.show-hidden-channels",
        section: 9,
        en: "Show Hidden Channels",
        ru: "Показывать скрытые каналы",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.dont-show-typing",
        section: 9,
        en: "Don't Show When You're Typing",
        ru: "Скрывать индикатор набора текста",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.custom-activity",
        section: 9,
        en: "Custom Activity",
        ru: "Своя активность",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.member-count",
        section: 9,
        en: "Server Member Count",
        ru: "Число участников сервера",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.extended-volume",
        section: 9,
        en: "Extended Volume",
        ru: "Расширенная регулировка громкости",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.fake-deafen",
        section: 9,
        en: "Fake Deafen",
        ru: "Ложное заглушение",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.stream-effects",
        section: 9,
        en: "Stream Effects",
        ru: "Эффекты стрима",
        discord_only: true,
    },
    SettingEntry {
        key: "plugins.voice-echo",
        section: 9,
        en: "Voice Echo",
        ru: "Повторять голос",
        discord_only: true,
    },
    SettingEntry {
        key: "plugins.voice-studio",
        section: 9,
        en: "Voice Studio",
        ru: "Эффекты голоса и саундпад",
        discord_only: true,
    },
    SettingEntry {
        key: "plugins.stream-clips",
        section: 9,
        en: "Stream Clips (Instant Replay)",
        ru: "Клипы стримов (Instant Replay)",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.tabs",
        section: 9,
        en: "Tabs (experimental)",
        ru: "Вкладки (экспериментально)",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.message-translator",
        section: 9,
        en: "Message Translator",
        ru: "Перевод сообщений (Message Translator)",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.message-translator-language",
        section: 9,
        en: "Message translation target language",
        ru: "Целевой язык перевода сообщений",
        discord_only: false,
    },
    SettingEntry {
        key: "plugins.chat-export",
        section: 9,
        en: "Chat Export (HTML / Markdown)",
        ru: "Скачать / экспортировать историю чата (Chat Export)",
        discord_only: false,
    },
    // 10 — Keybinds
    SettingEntry {
        key: "keybinds.add",
        section: 10,
        en: "Add a Keybind",
        ru: "Добавить клавишу",
        discord_only: false,
    },
    SettingEntry {
        key: "keybinds.defaults",
        section: 10,
        en: "Default keybinds",
        ru: "Стандартные комбинации",
        discord_only: false,
    },
    SettingEntry {
        key: "keybinds.all-shortcuts",
        section: 10,
        en: "All shortcuts (Ctrl+/)",
        ru: "Все сочетания (Ctrl+/)",
        discord_only: false,
    },
    // 11 — About
    SettingEntry {
        key: "about.auto-update",
        section: 11,
        en: "Automatically check for updates",
        ru: "Автоматически проверять обновления",
        discord_only: false,
    },
    // 12 — Accessibility
    SettingEntry {
        key: "accessibility.font-size",
        section: 12,
        en: "Chat font size",
        ru: "Размер шрифта чата",
        discord_only: false,
    },
    SettingEntry {
        key: "accessibility.scroll-speed",
        section: 12,
        en: "Scroll speed",
        ru: "Скорость прокрутки",
        discord_only: false,
    },
    SettingEntry {
        key: "accessibility.reduced-motion",
        section: 12,
        en: "Reduced motion",
        ru: "Уменьшение движения",
        discord_only: false,
    },
    SettingEntry {
        key: "accessibility.sync-reduced-motion",
        section: 12,
        en: "Sync with computer setting",
        ru: "Синхронизировать с настройкой системы",
        discord_only: false,
    },
    SettingEntry {
        key: "accessibility.enable-reduced-motion",
        section: 12,
        en: "Enable Reduced Motion",
        ru: "Включить уменьшение движения",
        discord_only: false,
    },
    SettingEntry {
        key: "accessibility.play-gifs",
        section: 12,
        en: "Play GIFs, emoji and stickers",
        ru: "Анимация GIF, эмодзи и стикеров",
        discord_only: false,
    },
];

fn section_name(id: i32, ru: bool) -> &'static str {
    SECTIONS
        .iter()
        .find(|s| s.id == id)
        .map_or("", |s| if ru { s.ru } else { s.en })
}

fn match_rank(title: &str, needle: &str) -> Option<u8> {
    let lower = title.to_lowercase();
    if lower == needle {
        Some(0)
    } else if lower.starts_with(needle) {
        Some(1)
    } else if lower.contains(needle) {
        Some(2)
    } else {
        None
    }
}

/// Searches setting titles and section titles case-insensitively with full
/// Unicode (including Cyrillic) support. Strictly excludes descriptions.
pub(super) fn search(query: &str, with_discord: bool, ru: bool) -> Vec<SettingsSearchHit> {
    let needle = query.trim().to_lowercase();
    if needle.is_empty() {
        return Vec::new();
    }

    let mut ranked: Vec<(u8, usize, SettingsSearchHit)> = Vec::new();
    let mut order = 0usize;

    for section in SECTIONS {
        if section.discord_only && !with_discord {
            continue;
        }
        let label = if ru { section.ru } else { section.en };
        let rank = match_rank(label, &needle).or_else(|| {
            if ru {
                match_rank(section.en, &needle).map(|r| r + 3)
            } else {
                None
            }
        });
        if let Some(rank) = rank {
            ranked.push((
                rank,
                order,
                SettingsSearchHit {
                    title: label.into(),
                    section_name: "".into(),
                    section_id: section.id,
                    key: "".into(),
                },
            ));
            order += 1;
        }
    }

    for entry in ENTRIES {
        if entry.discord_only && !with_discord {
            continue;
        }
        let label = if ru { entry.ru } else { entry.en };
        let rank = match_rank(label, &needle).or_else(|| {
            if ru {
                match_rank(entry.en, &needle).map(|r| r + 3)
            } else {
                None
            }
        });
        if let Some(rank) = rank {
            let parent = section_name(entry.section, ru);
            if ranked
                .iter()
                .any(|(_, _, hit)| hit.section_id == entry.section && hit.title.as_str() == label)
            {
                continue;
            }
            ranked.push((
                rank,
                order,
                SettingsSearchHit {
                    title: label.into(),
                    section_name: parent.into(),
                    section_id: entry.section,
                    key: entry.key.into(),
                },
            ));
            order += 1;
        }
    }

    ranked.sort_by_key(|(rank, idx, _)| (*rank, *idx));
    ranked.into_iter().map(|(_, _, hit)| hit).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    #[test]
    fn cyrillic_case_insensitive_title_search_finds_matching_settings() {
        let lower = search("показывать", true, true);
        let upper = search("ПОКАЗЫВАТЬ", true, true);
        let mixed = search("Показывать", true, true);
        assert_eq!(lower, upper);
        assert_eq!(lower, mixed);
        assert!(
            lower.len() >= 8,
            "expected multiple Cyrillic settings starting with Показывать, got {}",
            lower.len()
        );
        assert!(lower.iter().any(|hit| {
            hit.title == "Показывать скрытые каналы"
                && hit.section_id == 9
                && hit.key == "plugins.show-hidden-channels"
        }));
        assert!(lower.iter().any(|hit| {
            hit.title == "Показывать статистику стрима"
                && hit.section_id == 6
                && hit.key == "advanced.stream-stats"
        }));
        assert!(lower.iter().any(|hit| {
            hit.title == "Показывать текущую игру"
                && hit.section_id == 8
                && hit.key == "game.share-game"
        }));
    }

    #[test]
    fn search_excludes_setting_descriptions() {
        // These phrases appear in setting descriptions in ui/settings.slint, never in titles.
        for description_only in [
            "DeepFilterNet",
            "RNNoise",
            "giggles",
            "стук клавиш",
            "2.0:1",
        ] {
            assert!(
                search(description_only, true, true).is_empty(),
                "description-only term {description_only:?} must not match in RU"
            );
            assert!(
                search(description_only, true, false).is_empty(),
                "description-only term {description_only:?} must not match in EN"
            );
        }
    }

    #[test]
    fn hide_stream_preview_and_fake_deafen_and_translator_are_discoverable() {
        let ru = search("предпросмотр моего стрима", true, true);
        assert!(
            ru.iter()
                .any(|hit| hit.section_id == 1 && hit.key == "voice.hide-stream-preview")
        );
        let en = search("stream preview", true, false);
        assert!(
            en.iter()
                .any(|hit| hit.section_id == 1 && hit.key == "voice.hide-stream-preview")
        );
        // English fallback also works while UI is in Russian.
        let fallback = search("fake deafen", true, true);
        assert!(
            fallback
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.fake-deafen")
        );
        // Experimental section is removed and must not appear in search results.
        assert!(search("Experimental", true, false).is_empty());
        assert!(search("Экспериментальные", true, true).is_empty());
        // Stream Clips, Message Translator, and Chat Export plugins are discoverable in EN and RU.
        assert!(
            search("clip", true, false)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.stream-clips")
        );
        assert!(
            search("клип", true, true)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.stream-clips")
        );
        assert!(
            search("translation", true, false)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.message-translator-language")
        );
        assert!(
            search("translator", true, false)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.message-translator")
        );
        assert!(
            search("перевод", true, true)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.message-translator")
        );
        // Chat history export discoverable in EN and RU (including "скачать").
        assert!(
            search("export", true, false)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.chat-export")
        );
        assert!(
            search("скачать", true, true)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.chat-export")
        );
        assert!(
            search("экспорт", true, true)
                .iter()
                .any(|hit| hit.section_id == 9 && hit.key == "plugins.chat-export")
        );
        // Oversized upload auto-compression setting is discoverable in EN and RU.
        assert!(
            search("compress", true, false)
                .iter()
                .any(|hit| hit.section_id == 2 && hit.key == "messages.upload-compression")
        );
        assert!(
            search("сжатие", true, true)
                .iter()
                .any(|hit| hit.section_id == 2 && hit.key == "messages.upload-compression")
        );
    }

    #[test]
    fn every_setting_entry_has_unique_non_empty_key_wired_in_settings_slint() {
        let settings_slint = include_str!("../../ui/settings.slint");
        let mut seen = HashSet::new();
        for entry in ENTRIES {
            assert!(
                !entry.key.is_empty(),
                "entry {:?} must have a non-empty stable key",
                entry.en
            );
            assert!(
                seen.insert(entry.key),
                "duplicate settings search key {:?}",
                entry.key
            );
            let quoted = format!("\"{}\"", entry.key);
            assert!(
                settings_slint.contains(&quoted),
                "settings search key {} ({}) is missing from ui/settings.slint",
                entry.key,
                entry.en
            );
        }
    }

    #[test]
    fn section_hits_have_empty_key_and_setting_hits_have_non_empty_key() {
        let hits = search("Plugins", true, false);
        let section_hit = hits.iter().find(|h| h.title == "Plugins").unwrap();
        assert_eq!(section_hit.section_id, 9);
        assert!(section_hit.key.is_empty());

        let setting_hits = search("Clock", true, false);
        let setting_hit = setting_hits.iter().find(|h| h.title == "Clock").unwrap();
        assert_eq!(setting_hit.section_id, 2);
        assert_eq!(setting_hit.key, "messages.clock");
    }
}
