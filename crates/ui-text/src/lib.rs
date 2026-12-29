//! The two languages of the window: one key per string the owner reads.
//!
//! The catalogue is one exhaustive match per language, so a key that is missing a
//! translation does not compile. Placeholders (`{}`, `{name}`) are filled in by the
//! callers, which are the small `format!` helpers next to the data they describe.

use serde::{Deserialize, Serialize};

/// The language of the window and of the tray.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Lang {
    /// Русский.
    #[default]
    Ru,
    /// English.
    En,
}

impl Lang {
    /// The stored name of the language (`ru` / `en`).
    pub const fn code(self) -> &'static str {
        match self {
            Lang::Ru => "ru",
            Lang::En => "en",
        }
    }

    /// The other one.
    pub const fn toggled(self) -> Lang {
        match self {
            Lang::Ru => Lang::En,
            Lang::En => Lang::Ru,
        }
    }

    /// The language this system is set to: Russian for a `ru*` system, English for
    /// anything else. It only decides the first start, because the choice is stored.
    pub fn from_system() -> Lang {
        match system_language() {
            Some(tag) if tag.to_ascii_lowercase().starts_with("ru") => Lang::Ru,
            _ => Lang::En,
        }
    }
}

/// Guard feedback shared by the map and tray; no notification while playing.
pub fn game_guard_state(lang: Lang, reason: &str) -> String {
    let detail = match (lang, reason) {
        (_, "") => return String::new(),
        (Lang::Ru, "fullscreen") => "полный экран",
        (Lang::Ru, "cursor_confined") => "курсор ограничен",
        (Lang::Ru, "presentation") => "презентация",
        (Lang::Ru, "app_list") => "список приложений",
        (Lang::Ru, _) => "всегда",
        (Lang::En, "fullscreen") => "fullscreen",
        (Lang::En, "cursor_confined") => "cursor confined",
        (Lang::En, "presentation") => "presentation",
        (Lang::En, "app_list") => "app list",
        (Lang::En, _) => "always on",
    };
    match lang {
        Lang::Ru => format!("игровой режим · край выкл. · {detail}"),
        Lang::En => format!("game mode · edge off · {detail}"),
    }
}

/// The language tag of this system, when it names one.
#[cfg(windows)]
fn system_language() -> Option<String> {
    // `GetUserDefaultUILanguage` is the user's chosen UI language; its primary language
    // id is the low ten bits (ru is 0x19), which is all the window needs.
    let id = unsafe { windows_sys::Win32::Globalization::GetUserDefaultUILanguage() };
    let primary = id & 0x03ff;
    match primary {
        0x19 => Some("ru".to_owned()),
        _ => None,
    }
}

/// The language tag of this system, when it names one.
#[cfg(not(windows))]
fn system_language() -> Option<String> {
    system_tag(|name| std::env::var(name).ok())
}

#[cfg(not(windows))]
fn system_tag(mut env: impl FnMut(&str) -> Option<String>) -> Option<String> {
    ["LC_ALL", "LC_MESSAGES", "LANG"]
        .into_iter()
        .find_map(|name| env(name).filter(|value| !value.trim().is_empty()))
}

#[cfg(all(test, not(windows)))]
#[test]
fn blank_locale_overrides_do_not_hide_the_users_message_language() {
    let tag = system_tag(|name| {
        Some(
            match name {
                "LC_ALL" => "",
                "LC_MESSAGES" => "ru_RU.UTF-8",
                _ => "en_US.UTF-8",
            }
            .into(),
        )
    });
    assert_eq!(tag.as_deref(), Some("ru_RU.UTF-8"));
}

// Keep the exhaustive translation checks on the same list as the enum.
macro_rules! catalogue_keys {
    ($( $(#[$meta:meta])* $key:ident, )+) => {
        /// One string of the window.
        #[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
        pub enum Key {
            $( $(#[$meta])* $key, )+
        }

        #[cfg(test)]
        const EVERY: &[Key] = &[$(Key::$key),+];
    };
}

catalogue_keys! {
    AudioPlayer,
    AudioHide,
    AudioExpand,
    AudioCollapse,
    AudioSettings,
    AudioSystem,
    AudioEmpty,
    AudioReceiveMode,
    AudioShareMode,
    AudioStartReceive,
    AudioStopReceive,
    AudioStartShare,
    AudioStopShare,
    AudioPowerReceiveOff,
    AudioPowerReceiveOn,
    AudioPowerShareOff,
    AudioPowerShareOn,
    AudioPowerHint,
    AudioModeLocked,
    AudioReceiveOn,
    AudioShareOn,
    AudioStateDetails,
    AudioSelectReceiver,
    AudioSharingStopped,
    AudioSharingRequested,
    AudioSwitchingReceiver,
    AudioReceivingReady,
    AudioPlayerMixAllHint,
    AudioPlayerFollowFocusHint,
    AudioPlayerModeUnavailable,
    AudioPermissionDefault,
    AudioPermissionDeny,
    AudioPermissionAllow,
    AudioSystemConsentRequired,
    AudioUnavailable,
    AudioPrevious,
    AudioPlay,
    AudioPause,
    AudioNext,
    AudioSeek,
    AudioSeekUnavailable,
    AudioMute,
    AudioUnmute,
    AudioGain,
    AudioKeyExpired,
    AudioStop,
    AudioBuffering,
    AudioDegraded,
    AudioBackground,
    AudioPrimary,
    AudioEnabled,
    AudioRole,
    AudioListener,
    AudioListenerTarget,
    AudioNoTarget,
    AudioGroup,
    AudioInvalidGroup,
    AudioMode,
    AudioMixAll,
    AudioFollowFocus,
    AudioProfile,
    AudioEthernet,
    AudioWifi,
    AudioDevices,
    AudioOutputDevice,
    AudioCaptureDevice,
    AudioMicDevice,
    AudioDefaultDevice,
    AudioDefaultCapture,
    AudioDeviceMissing,
    AudioDeviceListIncomplete,
    AudioRefreshDevices,
    AudioOutputFallback,
    AudioResume,
    AudioUdpPort,
    AudioDebounce,
    AudioRamp,
    AudioBackgroundGain,
    AudioBackgroundMute,
    AudioPermissions,
    AudioPermissionHint,
    AudioSendPermission,
    AudioReceivePermission,
    AudioMicSendPermission,
    AudioMicReceivePermission,
    AudioMicControlPermission,
    AudioMediaPermission,
    AudioPeerVolume,
    AudioRemovePeer,
    AudioNoPeers,
    AudioUntrustedPeer,
    AudioStart,
    AudioStopSystem,
    AudioMicrophone,
    AudioMicControl,
    AudioMicPrivacy,
    AudioMicStreamingDeferred,
    AudioAllowDefaultMic,
    AudioMicSavedMute,
    AudioPttEnabled,
    AudioPttHotkey,
    AudioPttTarget,
    AudioPttPress,
    AudioMicStreaming,
    AudioExperimentalAcknowledged,
    AudioVirtualDevice,
    AudioPttRelease,
    AudioPttReleaseHint,
    AudioMicMute,
    AudioMicUnmute,
    AudioDiagnostics,
    AudioWaiting,
    AudioPending,
    AudioRefresh,
    AudioApply,
    AudioDraftHint,
    AudioDiscard,
    AudioGainPending,
    GuiQueueFull,
    AudioUnsaved,
    AudioInvalidNumber,
    RenameComputer,
    RenameComputerHint,
    ComputerName,
    InvalidComputerName,
    ComputerRenamed,
    LanChoiceChanged,
    LanCheckFailed,
    ScanningNetworks,
    ServiceRestarted,
    AddressSavedServiceRestarted,
    ClipboardPortWaiting,
    NetworkWaiting,
    SelectedNetworkWaiting,
    NetworkPortBusy,
    VideoTitle,
    VideoHelp,
    VideoRate,
    VideoGaps,
    VideoGoal,
    VideoBadRate,
    VideoBadInput,
    VideoMore,
    VideoResult,
    VideoSpread,
    VideoIntersects,
    VideoClear,
    WorkdayTitle,
    WorkdayHelp,
    WorkdayBegin,
    WorkdayFinish,
    WorkdayClear,
    WorkdayLive,
    WorkdayFinished,
    WorkdayTotal,
    WorkdayUnwanted,
    WorkdayStuck,
    WorkdayMark,
    WorkdayMarkStuck,
    WorkdayUndo,
    WorkdayUndoCrossing,
    WorkdayUndoStuck,
    WorkdayNote,
    WorkdayStale,
    ClipboardWithLink,
    IncomingWebLink,
    LinkTargetName,
    LinkOpenOn,
    LinkInvitation,
    LinkReview,
    LinkSendTo,
    LinkAsk,
    LinkOpenHere,
    LinkNeedsLocal,
    LinkCopyHint,
    LinkTrustHint,
    LinkInvalid,
    LinkExpired,
    LinkUnavailable,
    LinkSent,
    LinkDeclined,
    LinkChecking,
    LinkOpening,
    LinkHandedOff,
    LinkLaunchFailed,
    AlertLink,
    EditingShortcuts,
    EditingChoose,
    EditingHelp,
    EditingPaste,
    EditingRedo,
    EditingKeep,
    EditingUnsupported,
    EditingConflict,
    EditingSaved,
    AppCrossings,
    AppPolicyHelp,
    AppNotDetected,
    AppIdentifier,
    AppUseLast,
    AppBadName,
    AppEdgeLimit,
    AppEdgeSaved,
    AlertInput,
    AlertPairing,
    AlertFile,
    WorkspaceProfiles,
    ProfileSubtitle,
    ProfileNew,
    ProfileName,
    ProfileSave,
    ProfilePreview,
    ProfileSaved,
    ProfileApplied,
    ProfileUndo,
    ProfileApplying,
    ProfileBusy,
    ProfileScreensChanged,
    ProfileStale,
    ProfilePartial,
    ProfileAudioSkipped,
    ProfileWriteFailed,
    ProfilesUnreadable,
    ProfileBookChanged,
    ProfileNameRequired,
    ProfileExists,
    ProfilesFull,
    ProfileTooLarge,
    ProfileRemove,
    ProfilePrivacy,
    ProfilePreferred,
    ProfileSummary,
    ProfilePointer,
    ProfileVolume,
    ProfileMatch,
    ProfileBefore,
    ProfileAfter,
    ProfileLibrary,
    ProfileEmpty,
    ProfileSample,
    DragSavedFile,
    DragFileCancelled,
    FromFileClipboard,
    CopyReceivedFile,
    FileNotCopied,
    FileCopyFailed,
    FileCopyConfirmed,
    EnableFiles,
    DisableFiles,
    Files,
    FileSubtitle,
    FilePermission,
    FilePolicy,
    FileWaitingHere,
    FileRecipient,
    FileSender,
    FilePeerUnknown,
    FileToSend,
    FileOffline,
    FilePeerOff,
    ChooseFile,
    FilePath,
    FileGoingTo,
    FileDropHint,
    FilePickWayland,
    SendFile,
    FilePreparing,
    FileWaiting,
    FileIncoming,
    FileOpening,
    FileSending,
    FileReceiving,
    FileConfirming,
    FileSent,
    FileSaved,
    FileDeclined,
    FileInbox,
    FileBytesProgress,
    FileBytes,
    FileDecline,
    FileAccept,
    OpenReceivedFolder,
    FilePicking,
    FileOneOnly,
    PickerUnavailable,
    InboxUnavailable,
    FilesOff,
    FileNameRejected,
    FileSourceFailed,
    FileChanged,
    FileLimit,
    FileDisk,
    FileExists,
    FilePeerExists,
    FilePeerLimit,
    FilePeerFailed,
    FileUnknown,
    FileStale,
    FileTimeout,
    FileBusy,
    FileUnavailable,
    FileCancelled,
    FileSettingsFailed,
    FileNetwork,
    InputLanguage,
    SeparateLanguages,
    IndicateLanguage,
    ShareLanguage,
    ShareLockState,
    SeparateLanguagesHelp,
    IndicateLanguageHelp,
    ShareLanguageHelp,
    KwinLanguageHelp,
    LanguageUnavailable,
    ActivitySource,
    ActivityManual,
    ActivityAuto,
    ActivityHelp,
    ActivityBlocked,
    QuickClipboard,
    QuickClipboardUse,
    QuickClipboardOffline,
    QuickClipboardLoading,
    ClipboardSendProgress,
    ClipboardCopyProgress,
    FindClipboard,
    ClipboardSearching,
    ClipboardNothingFound,
    ClipboardSearchFailed,
    ClipboardTargetUnavailable,
    ClipboardTargetTimeout,
    ClipboardTargetFailed,
    FindClipboardReset,
    PauseClipboard,
    PauseClipboardFor,
    ResumeClipboard,
    ClipboardPaused,
    ClipboardPauseNote,
    ClipboardResumeFailed,
    ClipboardPauseRetry,
    ClipboardCopyQueued,
    ClipboardCopyFailed,
    ClipboardCopySuperseded,
    ClipboardCopyTimeout,
    ClipboardHistoryMissing,
    ZoomInMap,
    ZoomOutMap,
    BridgeFromTo,
    MapScreenLabel,
    MapScreenHelp,
    NoticeDismiss,
    ChooseDiscovered,
    FirstRunHint,
    GuideFind,
    GuideFindHint,
    GuideManual,
    GuideNearby,
    GuideRequest,
    GuideAcceptHint,
    GuideCompare,
    GuideCompareHint,
    GuideWaiting,
    GuideSideHelp,
    GuideWaitingForPeer,
    GuideOtherControls,
    GuideChooseAgain,
    GuideWaitLayout,
    GuideCheck,
    GuideCheckHelp,
    GuideOut,
    GuideLeaveLeft,
    GuideLeaveRight,
    GuideLeaveTop,
    GuideLeaveBottom,
    GuideReturn,
    GuideCheckTime,
    GuideCompleted,
    GuideOptional,
    GuideSkip,
    GuideStep,
    GuideControls,
    GuideConnection,
    GuideWaitAccess,
    GuideStartCheck,
    GuideNeedsPeer,
    AdviceOffline,
    AdviceUnpaired,
    AdviceInput,
    AdvicePortalDenied,
    AdvicePortalWaiting,
    AdvicePortalMissing,
    AdviceReceiveOnly,
    AdviceNoCapture,
    AdviceNoInject,
    AdviceControl,
    AdviceEmergency,
    AdviceGuard,
    AdviceFullscreen,
    AdviceRetry,
    AdviceLocalClipboard,
    AdviceClipMissing,
    AdviceNoLink,
    AdviceWaitForScreen,
    AdviceEnableBridge,
    AdviceSide,
    AdviceMap,
    AdviceNoRoute,
    CheckComputer,
    ScanBusy,
    ScanHelp,
    ScanNotReady,
    LastScan,
    ScanCount,
    ScanDetails,
    ScanUndecided,
    ScanSession,
    ScanPermissions,
    ScanPorts,
    ScanClock,
    ScanTray,
    ScanUpdateKey,
    ScanPrivate,
    ScanConfig,
    ScanDetailsHint,
    ReduceMotion,
    SystemReducesMotion,
    SystemTheme,
    EdgesPaused,
    PauseCrossings,
    PauseCrossingsFor,
    ResumeCrossings,
    ResumeCrossingsHint,
    QuitDesktop,
    QuitDesktopHint,
    PauseBlocksTrial,
    BridgeDesktop,
    RenameNotSaved,
    SettingsBusy,
    PreferenceNotSaved,
    PointerSpeed,
    PointerSlower,
    PointerFaster,
    PointerRulerHint,
    MatchPointerDistance,
    MatchPointerHint,
    ScrollOptions,
    ScrollSpeed,
    ReverseVertical,
    ReverseHorizontal,
    PointerTrial,
    PointerOffline,
    PointerRange,
    PointerSaved,
    PointerReverted,
    PointerTryActive,
    EnablePeerClipboard,
    CoreRestartForTools,
    DisplayProperties,
    AlignTransition,
    AlignHelp,
    AlignMeasured,
    AlignEstimated,
    AlignDesktop,
    TryTransition,
    UndoTrial,
    Readjust,
    KeepTrial,
    TrialTime,
    TrialReady,
    TrialAway,
    TrialReturned,
    TrialExpired,
    TrialEnded,
    TrialUndone,
    TrialBusy,
    TrialNoLink,
    TrialDesktopSplit,
    TrialOtherPair,
    TrialSpan,
    TrialBlocked,
    ShowGuides,
    GuidesUnavailable,
    GuideHereUnavailable,
    GuidePeerUnavailable,
    FindCursor,
    CursorUnavailable,
    LocatedCursor,
    NoKeyAssigned,
    DisableShortcut,
    AudioSharing,
    AudioReceiving,
    AudioSystemCaptureActive,
    AudioSystemCaptureInactive,
    AudioSendingUnknown,
    AudioNotSending,
    AudioMicControlActive,
    AudioMicCaptureActive,
    AudioMicMuted,
    AudioMicNotMuted,
    AudioPttPressed,
    AudioNativePttArmed,
    AudioNativePttNeedsRelease,
    AudioNativePttArmHint,
    AudioNativePttUnavailable,
    AudioNativePttUnknown,
    AudioNativePttHostClockUnavailable,
    AudioNativePttPortalFreshnessUnverifiable,
    AudioNativePttRegistrationUnavailable,
    AudioIdle,
    AudioStateIdle,
    AudioStateConsent,
    AudioStatePreparing,
    AudioStateCommit,
    AudioStatePath,
    AudioStateRunning,
    AudioStateRebuffering,
    AudioStateDevicePaused,
    AudioStateStopping,
    AudioStateFailed,
    AudioUnknown,
    TrayAudioPlayer,
    TrayAudioSettings,
    TrayAudioStopAll,
    TrayAudioMuteReceive,
    TrayAudioMuteMicrophone,
    TrayAudioReleasePtt,
    TrayAudioUnavailable,
    TrayAudioSharing,
    TrayAudioReceiving,
    TrayAudioMicrophoneControl,
    TrayAudioCaptureActive,
    TrayAudioFault,
    TrayAudioIdle,
    AudioConsentRequired,
    AudioRoleConflict,
    AudioUnsupportedBackend,
    AudioNoUdpPath,
    AudioPathNone,
    AudioPathNoPackets,
    AudioPathPeerProbes,
    AudioPathResponses,
    AudioPathAuthentication,
    AudioPathPorts,
    AudioPathFirewall,
    AudioPathUnavailable,
    AudioDeviceUnavailable,
    AudioVirtualMicMissing,
    AudioConfigWrite,
    AudioRevisionConflict,
    AudioStaleMedia,
    AudioUnsupportedCommand,
    AudioInvalidConfig,
    AudioCapabilityCapture,
    AudioCapabilityRender,
    AudioCapabilityMute,
    AudioCapabilityPtt,
    AudioCapabilityMedia,
    AudioAvailable,
    AudioUnsupported,
    AudioReasonFeature,
    AudioReasonPlatform,
    AudioReasonOs,
    AudioReasonExclusion,
    AudioReasonRelease,
    AudioReasonServer,
    AudioReasonPermission,
    AudioReasonDevice,
    AudioReasonSelection,
    AudioReasonWorker,
    AudioHealthCounters,
    AudioAdvanced,
    AudioDetails,
    AudioUseThisListener,
    AudioMixAllHint,
    AudioFollowFocusHint,
    AudioEthernetHint,
    AudioWifiHint,
    AudioListenerFrom,
    AudioMicControlInactive,
    AudioMilliseconds,
    /// «Пары»
    Pairs,
    /// «Клавиши»
    Keys,
    /// «Буфер обмена»
    Clipboard,
    /// «Диагностика»
    Diagnostics,
    /// «Настройки»
    Settings,
    /// Start this executable at user login.
    Autostart,
    /// LAN discovery and its pairing list.
    LanDiscovery,
    PairingRequests,
    PairingRequestWants,
    PairingRequestWaiting,
    PairingRequestAccept,
    PairingRequestDecline,
    PairingRequestDeclined,
    PairingRequestTimeout,
    PairingRequestBusy,
    PairingRequestDisabled,
    PairingRequestFailed,
    PairingRequestLegacy,
    PairingRequestIncoming,
    PairingRejected,
    PairingFailed,
    PairingSavedLinkFailed,
    PendingLayoutUnresolved,
    PendingLayoutWriteFailed,
    LayoutWriteFailed,
    GameMode,
    GameGuardAuto,
    GameGuardApps,
    GameGuardAlways,
    GameGuardOff,
    GameGuardBlockApps,
    GameGuardAllowApps,
    GameGuardAddCurrent,
    GameGuardSave,
    GameGuardWayland,
    GameGuardHelp,
    NearbyComputers,
    NoNearbyComputers,
    DiscoveryDisabled,
    DiscoveryExplanation,
    PairingWindowOpen,
    PairingWindowClosed,
    UnknownSystem,
    PhantomNotPaired,
    PhantomDisplaysUnknown,
    HideDiscovered,
    HiddenDiscovered,
    ShowDiscovered,
    /// «кому доверяет этот компьютер»
    WhoThisComputerTrusts,
    /// «горячие клавиши службы ввода»
    TheInputServiceSHotkeys,
    /// «скопировать здесь — вставить там»
    CopyHerePasteThere,
    /// «отчёт для разбора проблем»
    AReportForTroubleshooting,
    /// «адрес и служба»
    AddressAndService,
    /// «тема и фон»
    ThemeAndBackground,
    /// «Связи» (appearance row).
    AppearanceLinks,
    /// «Облака» (appearance row).
    AppearanceClouds,
    /// «Курсор» (appearance row).
    AppearanceCursor,
    /// «Слева»
    Left,
    /// «Справа»
    Right,
    /// «Сверху»
    Top,
    /// «Снизу»
    Bottom,
    /// «состояние»
    State,
    /// «раскладка»
    Layout,
    /// «взять управление»
    TakeControl,
    /// «отдать управление»
    GiveControlBack,
    /// «открыть окно сопряжения»
    OpenThePairingWindow,
    /// «подключиться по адресу»
    ConnectByAddress,
    /// «ответ на сопряжение»
    AnswerThePairing,
    /// «сохранить раскладку»
    SaveTheLayout,
    /// «буфер обмена»
    TheClipboard,
    /// «эффекты краёв»
    TheEdgeEffects,
    /// «удалить компьютер из пары»
    RemoveAComputerFromThePair,
    /// «сохранить диагностику»
    SaveTheDiagnostics,
    /// «забыть разрешения порталов»
    ForgetThePortalGrants,
    /// «повторить запуск службы ввода»
    StartTheInputServiceAgain,
    /// «остановить службу»
    StopTheService,
    /// «Готово: {}»
    Done,
    /// «Не получилось: {}»
    Failed,
    /// «Настройки не прочитаны ({}), показаны стандартные значения»
    TheSettingsWereNotReadTheDefaultsAreShown,
    /// «компьютер {}»
    ComputerNamed,
    /// «служба ещё не отвечала»
    TheServiceHasNotAnsweredYet,
    /// «Служба остановлена»
    TheServiceIsStopped,
    /// «Служба останавливается»
    TheServiceIsStopping,
    /// «запрос»
    Request,
    /// «Не удалось запустить службу: {}»
    CouldNotStartTheService,
    /// «не удалось запустить службу ({})»
    CouldNotStartTheService2,
    /// «Служба не ответила за {seconds} с»
    TheServiceDidNotAnswerInSeconds,
    /// «Сопряжение: партнёр {} предлагает сверить код»
    PairingOffersACodeToCompare,
    PairingCancelled,
    /// «без имени»
    WithoutAName,
    /// «Служба прислала неожиданный кадр ({})»
    TheServiceSentAnUnexpectedFrame,
    /// «Раскладка: ревизия {} от {}»
    LayoutRevisionFrom,
    /// «Раскладка: ревизия {} старше текущей {} — оставлена прежняя»
    LayoutRevisionIsOlderThanTheCurrentThePreviousOneWasKept,
    /// «Раскладка получена: ревизия {} от {}, участников {}»
    LayoutReceivedRevisionFromMembers,
    /// «Окно сопряжения открыто: {} ({} с)»
    ThePairingWindowIsOpenS,
    /// «Окно сопряжения закрыто»
    ThePairingWindowIsClosed,
    /// «Компьютер»
    ComputerTitle,
    /// «Ответ на неизвестный запрос ({})»
    AnAnswerToAnUnknownRequest,
    /// «{name} сопряжён»
    NameIsPaired,
    /// «Служба не отвечает»
    TheServiceIsNotAnswering,
    /// «Служба работает»
    TheServiceIsRunning,
    /// «Служба не запущена»
    TheServiceIsNotRunning,
    /// «Нет данных от службы»
    NoDataFromTheService,
    /// «Ввод здесь»
    InputHere,
    /// «Готовим переход…»
    PreparingTheSwitch,
    /// «другой компьютер»
    TheOtherComputer,
    /// «Управляете: {peer}»
    InputOnPeer,
    /// «Принимаете ввод от {peer}»
    ReceivingInput,
    /// «Управление у {peer}»
    ControlledElsewhere,
    ReturningInput,
    ClaimInput,
    ReturnInput,
    DisableClipboard,
    FastConnection,
    NormalConnection,
    SlowConnection,
    UnevenConnection,
    /// «Ввод остановлен из-за ошибки»
    InputStoppedBecauseOfAnError,
    /// «Ввод: служба сообщила неизвестное состояние ({other})»
    InputTheServiceReportedAnUnknownStateOther,
    /// «раскладка {}»
    Layout2,
    /// «Есть связь»
    Connected,
    /// «Нет связи»
    Disconnected,
    /// «Связь {} неактивна: экран не найден»
    LinkIsInactiveTheDisplayWasNotFound,
    /// «Связь {} неактивна: экран «{}» не найден»
    LinkIsInactiveDisplayWasNotFound,
    /// «экраны ещё не получены»
    TheDisplaysHaveNotArrivedYet,
    /// «Пока никого: откройте окно сопряжения»
    NobodyYetOpenThePairingWindow,
    /// «в сети»
    Online,
    /// «не в сети»
    Offline,
    /// «управляет клавиатурой»
    OwnsTheKeyboard,
    /// «не управляет клавиатурой»
    DoesNotOwnTheKeyboard,
    /// «неизвестно»
    Unknown,
    /// «нет данных от службы»
    NoDataFromTheService2,
    /// «сеанс владельца {}»
    TheOwnerSSession,
    /// «Этот компьютер»
    ThisComputerTitle,
    /// «нет владельца»
    NoOwner,
    /// «Служба ввода остановлена»
    TheInputServiceIsStopped,
    /// The Wayland receiver lost its native input session.
    WaylandInputDisconnected,
    /// «Нет аварийной клавиши: прервать захват клавиатуры на этом компьютере можно только мышью»
    NoEmergencyKeyTheKeyboardCanOnlyBeReleasedWithTheMouseHere,
    /// «Физический ввод на этом компьютере не завершает сеанс автоматически — переключение только с источника»
    PhysicalInputHereDoesNotEndTheSessionByItselfOnlyTheSourceCanSwitch,
    /// «Общий буфер обмена недоступен»
    TheSharedClipboardIsUnavailable,
    /// «Этот компьютер не принимает абсолютное положение курсора»
    ThisComputerDoesNotAcceptAnAbsolutePointerPosition,
    /// «Этот компьютер не может перехватывать ввод»
    ThisComputerCannotCaptureInput,
    /// «Этот компьютер не может вводить события»
    ThisComputerCannotInjectEvents,
    /// «Ограничение: {other}»
    LimitationOther,
    /// «Разрешение портала восстанавливается из сохранённого токена; диалог не ожидается»
    ThePortalGrantIsBeingRestoredFromTheSavedTokenNoDialogIsExpected,
    /// «Ожидается диалог разрешения портала — подтвердите его, иначе узел не сможет принять ввод»
    APortalPermissionDialogIsExpectedConfirmItOrThisNodeCannotTakeInput,
    /// «Доступ отклонён в диалоге разрешения. Нажмите «Забыть разрешения порталов» в настройках и попробуйте снова»
    AccessWasDeniedInThePermissionDialogPressForgetThePortalGrantsInTheSettingsAndTryAgain,
    /// «Порталы рабочего стола недоступны на этой системе»
    DesktopPortalsAreUnavailableOnThisSystem,
    /// «Wayland: перехват ввода возможен только через порталы рабочего стола»
    WaylandInputCanOnlyBeCapturedThroughDesktopPortals,
    /// «Последнее сообщение: {}»
    LastMessage,
    /// Network-only round trip and jitter, not motion-to-display latency.
    DelayJitterMs,
    /// «≈ {} мс»
    ApproxLatencyMs,
    /// «<1 мс»
    SubMillisecondLatency,
    /// «адрес не выбран — выберите адрес в списке и нажмите «Применить» снова»
    NoAddressIsSelectedPickOneInTheListAndPressApplyAgain,
    /// «каталоги настроек не определены — перезапустите окно без особых параметров»
    TheSettingsDirectoriesAreUnknownRestartTheWindowWithoutSpecialFlags,
    /// «Адрес сохранён»
    TheAddressIsSaved,
    /// «адрес не сохранён ({})»
    TheAddressWasNotSaved,
    /// «не удалось остановить службу ({why})»
    CouldNotStopTheServiceWhy2,
    /// «не удалось запустить обмен со службой: {error}»
    CouldNotStartTalkingToTheServiceError,
    /// «служба уже запущена и отвечает»
    TheServiceIsAlreadyRunningAndAnswering,
    /// «{program} не остановил процесс {pid} (код {code})»
    ProgramDidNotStopProcessPidCode,
    /// «неизвестен»
    Unknown2,
    /// «{program} не запустился: {error}»
    ProgramDidNotStartError,
    /// «не удалось определить каталоги: {why}»
    CouldNotWorkOutTheDirectoriesWhy,
    /// «Не удалось определить каталоги: {}»
    CouldNotWorkOutTheDirectories,
    /// «без кода»
    NoCode,
    /// «нет аварийной клавиши»
    NoEmergencyKey,
    /// «нет завершения сеанса по физическому вводу»
    TheSessionCannotBeEndedWithPhysicalInput,
    /// «общий буфер обмена недоступен»
    TheSharedClipboardIsUnavailable2,
    /// «нет абсолютного курсора»
    NoAbsolutePointer,
    /// «нет перехвата ввода»
    InputCannotBeCaptured,
    /// «нет ввода событий»
    EventsCannotBeInjected,
    /// «раскладку изменили на другом компьютере»
    TheLayoutWasChangedOnAnotherComputer,
    /// «документ раскладки неверный»
    TheLayoutDocumentIsInvalid,
    /// «нет координатора (владельца)»
    ThereIsNoCoordinatorOwner,
    /// «координатор не подтвердил правку»
    TheCoordinatorDidNotConfirmTheEdit,
    /// «такой правки больше нет»
    ThatEditIsGone,
    /// «этот компьютер не в паре»
    ThisComputerIsNotPaired,
    /// «не удалось записать список пар»
    CouldNotWriteThePeerList,
    /// «буфер обмена не включился»
    TheClipboardDidNotTurnOn,
    /// «не удалось записать файл диагностики»
    CouldNotWriteTheDiagnosticsFile,
    /// «не удалось договориться о сопряжении»
    ThePairingCouldNotBeAgreed,
    /// «окно сопряжения уже закрылось»
    ThePairingWindowIsAlreadyClosed,
    /// «окно сопряжения уже открыто»
    ThePairingWindowIsAlreadyOpen,
    /// «окно сопряжения не открыто»
    ThePairingWindowIsNotOpen,
    /// «адрес неверный»
    TheAddressIsWrong,
    /// «это сопряжение уже не ждёт ответа»
    ThisPairingIsNoLongerWaitingForAnAnswer,
    /// «взять управление не получилось»
    TakingControlDidNotWork,
    /// «переключение не получилось»
    TheSwitchDidNotWork,
    /// «порталы не ответили»
    ThePortalsDidNotAnswer,
    /// «агент ввода потерян»
    TheInputAgentIsGone,
    /// «ядро не поняло запрос»
    TheCoreDidNotUnderstandTheRequest,
    /// «код {other}»
    CodeOther,
    /// «запрос управления принят»
    ControlRequestAccepted,
    /// «управление отдано»
    ControlWasGivenBack,
    /// «подключение начато»
    Connecting,
    /// «ответ отправлен»
    TheAnswerWasSent,
    /// «раскладка сохранена»
    TheLayoutIsSaved,
    /// «буфер обмена переключён»
    TheClipboardWasSwitched,
    /// «эффекты краёв переключены»
    TheEdgeEffectsWereSwitched,
    /// «компьютер удалён из пары»
    TheComputerWasRemovedFromThePair,
    /// «разрешения порталов забыты»
    ThePortalGrantsWereForgotten,
    /// «повторный запуск службы ввода начат»
    TheInputServiceIsStartingAgain,
    /// «остановка службы начата»
    TheServiceIsStopping2,
    /// «диагностика сохранена»
    TheDiagnosticsAreSaved,
    /// «окно сопряжения открыто»
    ThePairingWindowIsOpen,
    /// «ядро ответило»
    TheCoreAnswered,
    /// «раскладку изменили на другом компьютере — перетащите ещё раз»
    TheLayoutWasChangedOnAnotherComputerDragItAgain,
    /// «коды не совпали или партнёр отказался»
    TheCodesDidNotMatchOrThePartnerRefused,
    /// «Поставьте компьютер рядом с соседом, без пересечений»
    PutTheComputerNextToANeighbourWithoutOverlaps,
    /// «Сохранено»
    Saved,
    /// «компьютер»
    Computer,
    /// «компьютера»
    ComputersFew,
    /// «компьютеров»
    ComputersMany,
    /// «экран»
    Display,
    /// «экрана»
    DisplaysFew,
    /// «экранов»
    DisplaysMany,
    /// «ввод»
    Input,
    /// «этот компьютер»
    ThisComputer,
    /// «этот компьютер · {backend}»
    ThisComputerBackend,
    /// «ввод здесь»
    InputHere2,
    /// «офлайн»
    Offline2,
    /// «Светлая тема»
    LightTheme,
    /// «Тёмная тема»
    DarkTheme,
    /// «Оформление»
    Appearance,
    /// «Открыть окно сопряжения»
    OpenThePairingWindow2,
    /// «Удалить»
    Remove,
    /// «Удалить «{}» из пары? Сопрягать придётся заново.»
    RemoveFromThePairYouWillHaveToPairAgain,
    /// «Да, удалить»
    YesRemove,
    /// «Отмена»
    Cancel,
    /// «Пусто»
    Empty,
    /// «Пока никого: откройте окно сопряжения.»
    NobodyYetOpenThePairingWindow2,
    /// «Аварийная»
    Emergency,
    /// «На этой системе аварийная клавиша недоступна: прервать захват клавиатуры можно только мышью.»
    TheEmergencyKeyIsUnavailableOnThisSystemTheKeyboardCanOnlyBeReleasedWithTheMouse,
    /// «Всегда возвращает мышь и клавиатуру этому компьютеру — даже если служба зависла.»
    AlwaysGivesTheMouseAndKeyboardBackToThisComputerEvenIfTheServiceIsStuck,
    /// «Общий буфер»
    SharedClipboard,
    /// «Включён»
    On,
    /// «Выключен»
    Off,
    /// «Применяем…»
    Applying,
    /// «Эта система не может передавать содержимое буфера обмена»
    ThisSystemCannotCarryTheClipboard,
    /// «Текст можно копировать на одном компьютере и вставлять на другом»
    TextCanBeCopiedOnOneComputerAndPastedOnTheOther,
    /// «Общий буфер обмена выключен»
    TheSharedClipboardIsOff,
    /// «Отправка текста»
    PortalClipboardText,
    /// «Приём работает. Без метки безопасности текст отсюда не отправляется.»
    PortalClipboardRestricted,
    /// «Разрешить»
    AllowPortalText,
    /// «Блокировать»
    BlockPortalText,
    /// Risk of sharing unclassified clipboard text.
    PortalClipboardRisk,
    /// «Служба сообщила: общий буфер обмена недоступен»
    TheServiceReportedThatTheSharedClipboardIsUnavailable,
    /// «Что передаётся»
    WhatIsCarried,
    /// «Только текст. Файлы и изображения — нет.»
    TextOnlyNoFilesNoImages,
    /// «Текст и изображения. Файлы — нет.»
    TextAndImagesNoFiles,
    /// «Изображения»
    Images,
    /// «Эта система не может передавать изображения»
    ThisSystemCannotSendImages,
    /// «Изображения передаются как PNG в пределах заданного размера и не сохраняются в истории»
    ImagesAreSentAsPngUpToTheConfiguredSizeAndAreNotKeptInHistory,
    /// «Содержимое буфера не попадает в отчёты диагностики»
    TheClipboardNeverReachesTheDiagnosticsReports,
    /// «Отчёт»
    Report,
    /// «Сохранить диагностику»
    SaveTheDiagnostics2,
    /// «Отчёт ещё не сохранялся»
    NoReportHasBeenSavedYet,
    /// «Служба запишет отчёт без ключей и содержимого буфера обмена»
    TheServiceWritesTheReportWithoutKeysAndWithoutTheClipboard,
    /// «Каталог»
    Directory,
    /// «каталог состояния службы не определён»
    TheServiceSStateDirectoryIsUnknown,
    /// «Повторить запуск»
    StartAgain,
    /// «Состояние»
    State2,
    /// «Связь: {}»
    Link,
    /// «Адрес в LAN»
    LANAddress,
    AutomaticLan,
    AutomaticLanHint,
    /// «Применить»
    Apply,
    /// «После «Применить» служба перезапустится с новым адресом»
    AfterApplyTheServiceRestartsOnTheNewAddress,
    /// «Служба»
    Service,
    /// «Версия»
    Version,
    CheckUpdates,
    StartupUpdates,
    UpdateAllComputers,
    AllowRemoteUpdates,
    VersionUnknown,
    UpdatePending,
    UpdateRestarting,
    UpdateCoreTimeout,
    UpdateDone,
    UpdateRefused,
    UpdateUnreachable,
    UpdatePeersFirst,
    RemoteUpdateNotice,
    RemoteUpdateFromVersion,
    RemoteUnpairNotice,
    PairingMaybeRemoved,
    CheckingUpdates,
    UpToDate,
    UpdateAvailable,
    InstallUpdate,
    UpdateLater,
    SkipUpdate,
    UpdateDetails,
    UpdateConfirm,
    DownloadingUpdate,
    UpdateNoPermission,
    UpdateError,
    /// «Установкой управляет пакетный менеджер ({}): обновите пакетом»
    UpdatePackageManaged,
    UpdateStopFailed,
    /// «Перезапустить»
    Restart,
    /// «Остановить»
    Stop,
    /// «Настройки созданы автоматически (config.toml).»
    TheSettingsWereCreatedAutomaticallyConfigToml2,
    /// «Понятно»
    Understood,
    /// «Порталы»
    Portals,
    /// «Забыть разрешения порталов»
    ForgetThePortalGrants2,
    /// «Служба попросит разрешения заново»
    TheServiceWillAskForTheGrantsAgain,
    /// «сочетание клавиш»
    KeyboardShortcut,
    /// «сочетание клавиш сохранено»
    KeyboardShortcutSaved,
    /// «История»
    History,
    /// «Обновить»
    Refresh,
    /// «Очистить историю»
    ClearHistory,
    /// «Копировать»
    Copy,
    /// The local computer sent this item to the named peer.
    Sent,
    /// «Получено»
    Received,
    /// Local copy, without implying a remote transfer.
    Copied,
    /// «До 30 текстов в памяти. Помеченные секреты не сохраняются.»
    ClipboardHistoryPrivacy,
    /// «История пока пуста»
    TheHistoryIsEmptyForNow,
    /// «Передача»
    Transfer,
    /// Direction, peer, age and a localized human-readable size.
    HistoryEntryMetadata,
    SendClipboardTo,
    ClipboardSentTo,
    ClipboardSendFailed,
    ClipboardRouting,
    ClipboardFollow,
    ClipboardBroadcast,
    ClipboardFollowHint,
    ClipboardBroadcastHint,
    /// «Очистить историю на этом компьютере?»
    ConfirmClearHistory,
    /// «только что»
    JustNow,
    /// «минуту назад»
    AMinuteAgo,
    /// «{n} минуту назад» (1, 21, 31 … минут)
    MinutesAgoOne,
    /// «{n} минуты назад» (2–4, 22–24 … минут)
    MinutesAgoFew,
    /// «{n} минут назад» (5–20, 25–30 … минут)
    MinutesAgoMany,
    /// «час назад»
    AnHourAgo,
    /// «{n} час назад» (21 час)
    HoursAgoOne,
    /// «{n} часа назад» (2–4, 22, 23 часа)
    HoursAgoFew,
    /// «{n} часов назад» (5–20 часов)
    HoursAgoMany,
    /// «вчера»
    Yesterday,
    /// «{n} день назад» (21 день)
    DaysAgoOne,
    /// «{n} дня назад» (2–4, 22–24 дня)
    DaysAgoFew,
    /// «{n} дней назад» (5–20 дней)
    DaysAgoMany,
    /// «Б»
    BytesAbbreviation,
    /// «КиБ»
    KibibytesAbbreviation,
    /// «МиБ»
    MebibytesAbbreviation,
    /// «история буфера обмена»
    TheClipboardHistory,
    /// «скопировать из истории»
    CopyFromTheHistory,
    /// «очистить историю буфера»
    ClearTheClipboardHistory,
    /// «история буфера обновлена»
    TheClipboardHistoryIsRefreshed,
    /// Only after the local clipboard acknowledged the plain-text write.
    TheTextIsCopied,
    /// «история буфера очищена»
    TheClipboardHistoryIsCleared,
    /// «Открыть Bifrost»
    OpenBifrost,
    /// «Передать ввод → {}»
    SendInputTo,
    /// «Остановить службу»
    StopTheService2,
    /// «Выход (служба продолжит работать)»
    QuitTheServiceKeepsRunning,
    /// «Язык»
    Language,
    /// «Сопряжение»
    Pairing,
    /// «Следующий компьютер»
    NextComputer,
    /// «Вернуться сюда»
    ReturnHere,
    /// Release Source automatic local silence without stopping sharing.
    SourceLocalSoundReleaseHint,
    /// «Забрать управление»
    ClaimOwnership,
    /// «Изменить»
    Change,
    /// «По умолчанию»
    Reset,
    /// «Нажмите сочетание. Esc — отмена.»
    PressAShortcutEscCancels,
    /// «Недоступно»
    Unavailable,
    /// «Ожидаем состояние службы»
    WaitingForTheServiceStatus,
    /// «Недопустимое сочетание»
    InvalidShortcut,
    /// «адрес не выбран»
    NoAddressIsSelected,
    /// «Выберите адрес в локальной сети в настройках.»
    PickAnAddressOnTheLocalNetworkInTheSettings,
    /// «Этот адрес вводят на другом компьютере. Сменить — в настройках.»
    ThisAddressIsTypedOnTheOtherComputerChangeItInTheSettings,
    /// «Окно сопряжения»
    PairingWindow,
    /// «] {left} с»
    LeftS,
    /// «Скажите этот адрес владельцу другого компьютера. Окно закроется само.»
    TellThisAddressToTheOtherComputerSOwnerTheWindowClosesByItself,
    ClosePairingWindow,
    /// «На одном компьютере откройте окно, на другом введите адрес.»
    OpenTheWindowOnOneComputerAndTypeTheAddressOnTheOther,
    /// «Окно закроется само через 120 секунд»
    TheWindowClosesByItselfIn120Seconds,
    /// «Подключиться по адресу»
    ConnectByAddress2,
    /// «Адрес с экрана другого компьютера»
    TheAddressFromTheOtherComputerSScreen,
    /// «Подключиться»
    Connect,
    /// «Подключаемся…»
    Connecting2,
    /// «Адрес показывает окно сопряжения на другом компьютере»
    TheOtherComputerSPairingWindowShowsTheAddress,
    /// «Код сопряжения»
    PairingCode,
    /// A legacy or unknown SAS ceremony needs an explicit, non-blocking warning.
    LegacyPairingWarning,
    /// « подключается — коды совпадают?»
    IsConnectingDoTheCodesMatch,
    /// «Да, совпадают»
    YesTheyMatch,
    /// «Нет»
    No,
    /// «Свернуть»
    Collapse,
    /// «Подробнее»
    Details,
    /// «ЭТОТ · SHA-256 {}»
    THISSHA256,
    /// «Отпечатки совпадают, а коды нет — не соглашайтесь.»
    TheFingerprintsMatchButTheCodesDoNotDoNotAgree,
    /// «Пара создана»
    ThePairIsMade,
    /// «{name} сопряжён. Доверие сохранено — повторять не нужно.»
    NameIsPairedTheTrustIsSavedNoNeedToRepeatThis,
    /// «Готово»
    Done3,
    /// «Подключаемся к другому компьютеру…»
    ConnectingToTheOtherComputer,
    /// «Ждём, пока другой компьютер подключится…»
    WaitingForTheOtherComputerToConnect,
    /// «Код появится после подключения»
    TheCodeAppearsAfterTheConnection,
    /// «Шесть цифр появятся на обоих экранах одновременно»
    SixDigitsAppearOnBothScreensAtOnce,
    /// «Внешний вид»
    Appearance2,
    /// «Тема»
    Theme,
    /// «Светлая»
    Light,
    /// «Тёмная»
    Dark,
    /// «ASCII-мост»
    ASCIIIsoline,
    /// «Линия»
    Line,
    /// «Фон · частицы»
    BackgroundParticles,
    /// «Собираются»
    Gather,
    /// «Разлетаются»
    Scatter,
    /// «Без движения»
    Still,
    /// «Скорость частиц»
    ParticleSpeed,
    /// «ASCII-облака»
    ASCIIClouds,
    /// «Без облаков»
    NoClouds,
    /// «Эффекты у краёв»
    EdgeEffects,
    /// «Прятать курсор, пока ввод на другой машине»
    HideTheCursorWhileInputIsOnAnotherComputer,
    /// «Раскладка ещё не получена»
    TheLayoutHasNotArrivedYet,
    AddComputer,
    ContinuePairing,
    ClosePanel,
    ArrangeMonitors,
    FitMonitors,
    /// «Запустить»
    Start,
    /// «Ещё раз»
    OnceMore,
    EnableBridge,
    DisableBridge,
    BridgeDisabled,
    BridgeShortCandidate,
    BridgeAllSegments,
    BridgeProperties,
    EdgeBehavior,
    ArmEdge,
    EdgeFree,
    EdgeFreeHint,
    EdgeSmart,
    EdgeSmartHint,
    EdgeResistance,
    EdgeResistanceHint,
    EdgeDwell,
    EdgeDwellHint,
    EdgeShortcut,
    EdgeShortcutHint,
    EdgeBlocked,
    EdgeBlockedHint,
    EdgeNeedsKey,
    EdgeMilliseconds,
    EdgeCorners,
    EdgeControls,
    EdgeTaskbar,
    EdgeNoStrip,
    EdgeTaskbarHint,
    EdgePortal,
    EdgeLighter,
    EdgeFirmer,
    EdgeInvalid,
    EdgeLimit,
    EdgeStale,
    EdgeSaved,
    BridgeEndpoints,
    BridgeLengths,
    DiagonalInches,
    SizeSource,
    SizeSourceAuto,
    SizeSourceManual,
    SizeSourceUnknown,
    ResetDisplaySize,
    DisplaySizeMapOnly,
    InvalidDiagonal,
    ResizeDisplay,
    ApplyDisplaySize,
    ShiftDragDisplay,
    /// «Диагностика Bifrost» — the `bifrost doctor` report heading.
    DoctorTitle,
    /// «Проверок: {} · …» — the report footer, six counts.
    DoctorSummary,
    /// «Сборка»
    DoctorGroupBuild,
    /// «Сеанс и бэкенд»
    DoctorGroupSession,
    /// «Файлы и каталоги»
    DoctorGroupPaths,
    /// «Ядро и порты»
    DoctorGroupCore,
    /// «Система»
    DoctorGroupSystem,
    /// «ОК»
    DoctorStatusPass,
    /// «ВНИМ»
    DoctorStatusWarn,
    /// «ОШИБ»
    DoctorStatusFail,
    /// «ПРОП»
    DoctorStatusSkipped,
    /// «НЕИЗВ»
    DoctorStatusUnknown,
    /// «Версия и протокол»
    DoctorBuildVersion,
    /// «Bifrost {}, протокол {}.{}, …»
    DoctorBuildVersionDetail,
    /// «Ключ подписи релизов»
    DoctorReleaseKey,
    /// «Ed25519, SPKI {} байт; …»
    DoctorReleaseKeyOk,
    /// «встроенный ключ подписи релизов непригоден: {}»
    DoctorReleaseKeyBad,
    /// «Сеанс и выбранный бэкенд»
    DoctorSessionBackend,
    /// «сеанс {}, бэкенд {}»
    DoctorSessionBackendOk,
    /// «сеанс не поддерживается: {}»
    DoctorSessionBackendUnsupported,
    /// «Расширения X11»
    DoctorSessionX11,
    /// «XTEST, XInput2 и RANDR на месте»
    DoctorSessionX11Ok,
    /// «не хватает расширений: {}»
    DoctorSessionX11Missing,
    /// «X-сервер недоступен: расширения не проверялись»
    DoctorSessionX11Skipped,
    /// «Порталы рабочего стола»
    DoctorSessionPortals,
    /// «InputCapture {}, RemoteDesktop {}, Clipboard {}, GlobalShortcuts {}; реализация: {}»
    DoctorSessionPortalsDetail,
    /// «шина сеанса недоступна: версии порталов не прочитаны»
    DoctorSessionPortalsSkipped,
    /// «Возможности сеанса»
    DoctorSessionCapabilities,
    /// «заявлено: {}; недоступно: {}»
    DoctorSessionCapabilitiesDetail,
    DoctorWaylandCapabilities,
    /// «{}: доступен только владельцу, запись есть»
    DoctorDirPresentOwnerOnly,
    /// «{}: отсутствует; первый запуск `bifrost run` создаёт его»
    DoctorDirMissing,
    /// «{}: существует, но это не каталог»
    DoctorDirNotADirectory,
    /// «{}: владелец не может писать (режим {})»
    DoctorDirNotWritable,
    /// «{}: доступен другим пользователям (режим {})»
    DoctorDirWiderThanOwner,
    /// «{}: не удалось прочитать: {}»
    DoctorUnreadable,
    /// «Приватный ключ узла»
    DoctorIdentityKey,
    /// «файл есть, доступен только владельцу, {} байт»
    DoctorIdentityKeyOk,
    /// «файла нет: узел ещё не создавал личность»
    DoctorIdentityKeyMissing,
    /// «файл доступен не только владельцу: ядро откажется стартовать»
    DoctorIdentityKeyInsecure,
    /// «Хранилище доверия»
    DoctorTrustStore,
    /// «записей {}: активных {}, отозванных {}»
    DoctorTrustStoreOk,
    /// «файла нет: ни один компьютер не сопряжён»
    DoctorTrustStoreMissing,
    /// «основной файл не прочитался, загружена резервная копия; записей {}: активных {}, отозванных {}»
    DoctorTrustStoreRecovered,
    /// «файл и резервная копия не читаются: {}»
    DoctorTrustStoreCorrupt,
    /// «Файл конфигурации»
    DoctorConfig,
    /// «config_version {}, документ валиден; резервная копия: {}»
    DoctorConfigOk,
    /// «файла нет: первый запуск `bifrost run` создаёт его»
    DoctorConfigMissing,
    /// «документ не прошёл проверку: {}»
    DoctorConfigInvalid,
    /// «не TOML, неизвестный ключ или неверный тип»
    DoctorConfigErrorParse,
    /// «ошибка ввода-вывода: {}»
    DoctorConfigErrorIo,
    /// «config_version отсутствует»
    DoctorConfigErrorMissingVersion,
    /// «config_version {} не поддерживается»
    DoctorConfigErrorUnsupportedVersion,
    /// «{}: ожидается {}»
    DoctorConfigErrorInvalid,
    /// «файл держит другой писатель»
    DoctorConfigErrorLocked,
    /// «документ не читается»
    DoctorConfigErrorOther,
    /// «Запущенное ядро»
    DoctorCoreRunning,
    /// «ядро отвечает по локальному каналу управления»
    DoctorCoreRunningYes,
    /// «ядро не запущено»
    DoctorCoreRunningNo,
    /// «не удалось опросить канал управления: {}»
    DoctorCoreRunningUnknown,
    /// «нет пригодного runtime-каталога, спрашивать некого»
    DoctorCoreNoRuntimeDirectory,
    /// «не удалось построить локальный канал управления»
    DoctorCoreNoEndpoint,
    /// «не удалось запустить локальный runtime»
    DoctorCoreNoRuntime,
    /// «канал управления ответил не на тот запрос»
    DoctorCoreUnexpectedReply,
    /// «канал управления не ответил вовремя»
    DoctorCoreTimeout,
    /// «Порты из конфигурации»
    DoctorPorts,
    /// «ввод {} / буфер {}; документированные значения — {} / {}»
    DoctorPortsOk,
    /// «порт ввода и порт буфера совпадают: {}; второй слушатель не поднимется»
    DoctorPortsCollide,
    /// «Слушатель ввода»
    DoctorInputListener,
    /// «порт ввода {} свободен»
    DoctorInputListenerOk,
    /// «порт {} занять нельзя: {}»
    DoctorInputListenerBusy,
    /// «Слушатель общего буфера»
    DoctorClipboardListener,
    /// «порт буфера {} свободен»
    DoctorClipboardListenerOk,
    /// «порт {} занять нельзя: {}»
    DoctorClipboardListenerBusy,
    /// «UDP-порт обнаружения»
    DoctorDiscovery,
    /// «UDP {} свободен»
    DoctorDiscoveryOk,
    /// «UDP {} занять нельзя: {}»
    DoctorDiscoveryBusy,
    /// «Часы»
    DoctorClock,
    /// «монотонные часы читаются; системное время {}»
    DoctorClockOk,
    /// «монотонные часы недоступны: дедлайны ввода не могут быть выданы»
    DoctorClockNoMonotonic,
    /// «системное время {} раньше даты первого релиза: записи с отметками времени будут неверными»
    DoctorClockWallBeforeRelease,
    /// «Аудио (только конфигурация)»
    DoctorAudio,
    /// «включено: {}, роль: {}, медиа-порт: {}; устройства и возможности doctor не опрашивает»
    DoctorAudioDetail,
    /// «неприменимо на этой ОС»
    DoctorNotApplicable,
    /// «не обычный файл»
    DoctorNotARegularFile,
    /// «нет пригодного runtime-каталога: цепочка XDG_RUNTIME_DIR → /run/user/<uid> → /tmp/bifrost-<uid> не дала результата»
    DoctorRuntimeMissing,
    /// «Портальные токены»
    DoctorPortalRestore,
    /// «файл есть, доступен только владельцу, {} байт; содержимое не читается»
    DoctorPortalRestoreOk,
    /// «файла нет: портальные разрешения ещё не выдавались»
    DoctorPortalRestoreMissing,
    /// «файл доступен не только владельцу»
    DoctorPortalRestoreInsecure,
    /// «Значок в трее»
    DoctorTray,
    /// «значок на экране: трей запущен и сообщил готовность»
    DoctorTrayReady,
    /// «значка нет: трей не запущен или хост трея его не принял; наличие StatusNotifierWatcher отсюда не видно»
    DoctorTrayNotReady,
    /// «проверка не выполнялась: {}»
    DoctorSkippedBecause,
    /// «Каталог конфигурации»
    DoctorDirConfig,
    /// «Каталог данных»
    DoctorDirData,
    /// «Каталог состояния»
    DoctorDirState,
    /// «Каталог журналов»
    DoctorDirLogs,
    /// «Runtime-каталог»
    DoctorDirRuntime,
    /// «есть»
    DoctorYes,
    /// «нет»
    DoctorNo,
    /// «основной файл не прочитался, документ взят из резервной копии»
    DoctorConfigRecovered,
    /// «сеанс не X11: расширения X11 не требуются»
    DoctorSessionX11NotNeeded,
    /// «сеанс не Wayland: порталы не требуются»
    DoctorSessionPortalsNotNeeded,
    /// «ядро запущено: проба портов запрещена, пока оно держит слушатели»
    DoctorSkipCoreRunning,
    /// «конфигурация не прочитана»
    DoctorSkipNoConfig,
    /// «обнаружение выключено в конфигурации»
    DoctorSkipDiscoveryOff,
    /// «общий буфер выключен в конфигурации: слушателя нет»
    DoctorSkipClipboardOff,
    /// «сеанс не поддерживается: возможностей нет»
    DoctorSkipSessionUnsupported,
    /// «не удалось проверить значок в трее: маркер недоступен»
    DoctorTrayUnprobed,
}

/// The text of `key` in `lang`.
pub const fn text(lang: Lang, key: Key) -> &'static str {
    match lang {
        Lang::Ru => ru(key),
        Lang::En => en(key),
    }
}

/// The Russian strings, as the mockup writes them.
const fn ru(key: Key) -> &'static str {
    match key {
        Key::AudioPlayer => "Аудиоплеер",
        Key::AudioHide => "Скрыть плеер",
        Key::AudioExpand => "Развернуть плеер",
        Key::AudioCollapse => "Свернуть плеер",
        Key::AudioSettings => "Настройки аудио",
        Key::AudioSystem => "Системный звук",
        Key::AudioEmpty => "Нет активных аудиопотоков",
        Key::AudioReceiveMode => "Принимать звук",
        Key::AudioShareMode => "Передавать звук",
        Key::AudioStartReceive => "Включить приём",
        Key::AudioStopReceive => "Остановить приём",
        Key::AudioStartShare => "Включить передачу",
        Key::AudioStopShare => "Остановить передачу",
        Key::AudioPowerReceiveOff => "Приём выключен",
        Key::AudioPowerReceiveOn => "Приём включён",
        Key::AudioPowerShareOff => "Передача выключена",
        Key::AudioPowerShareOn => "Передача включена",
        Key::AudioPowerHint => "Одна кнопка для включения и выключения",
        Key::AudioModeLocked => "Сначала выключите системный звук: режим меняется только на выключенном маршруте, чтобы не оборвать его молча.",
        Key::AudioReceiveOn => "Приём идёт",
        Key::AudioShareOn => "Передача идёт",
        Key::AudioStateDetails => "Состояние и подробности",
        Key::AudioSelectReceiver => "Выберите доверенный приёмник, затем включите передачу.",
        Key::AudioSharingStopped => "Передача выключена. Включите её, когда будете готовы.",
        Key::AudioSharingRequested => "Подключаем системный звук. Передача ещё не началась.",
        Key::AudioSwitchingReceiver => "Переключаем приёмник…",
        Key::AudioReceivingReady => "Приём разрешён. Ожидаем звук от источника.",
        Key::AudioPlayerMixAllHint => "Смешивать всё: все источники звучат вместе. Нажмите, чтобы выделять звук компьютера, которым управляете (за фокусом).",
        Key::AudioPlayerFollowFocusHint => "За фокусом: громче компьютер, которым управляете, остальные тише. Нажмите, чтобы смешивать все источники без приглушения.",
        Key::AudioPlayerModeUnavailable => "Режим меняется только на подключённом приёмнике после получения настроек и завершения текущего запроса.",
        Key::AudioPermissionDefault => "По общему разрешению",
        Key::AudioPermissionDeny => "Запретить",
        Key::AudioPermissionAllow => "Разрешить",
        Key::AudioSystemConsentRequired => "На принимающем компьютере выберите «Принимать звук» и нажмите «Включить приём». Если приём уже включён, проверьте явные запреты для передающего компьютера в дополнительных настройках.",
        Key::AudioUnavailable => "Управление звуком недоступно. Запустите службу Bifrost и проверьте подключение.",
        Key::AudioPrevious => "Предыдущий трек",
        Key::AudioPlay => "Воспроизвести",
        Key::AudioPause => "Приостановить",
        Key::AudioNext => "Следующий трек",
        Key::AudioSeek => "Перейти к позиции трека",
        Key::AudioSeekUnavailable => "Перемотка недоступна в текущем сеансе",
        Key::AudioMute => "Выключить звук этого компьютера",
        Key::AudioUnmute => "Включить звук этого компьютера",
        Key::AudioGain => "Громкость на этом компьютере",
        Key::AudioKeyExpired => "Не удалось обновить ключ аудио. Включите передачу снова.",
        Key::AudioStop => "Остановить аудиопоток",
        Key::AudioBuffering => "Буферизация",
        Key::AudioDegraded => "Нестабильный звук",
        Key::AudioBackground => "Фоновый поток",
        Key::AudioPrimary => "Основной поток",
        Key::AudioEnabled => "Включить системный звук",
        Key::AudioRole => "Роль аудио",
        Key::AudioListener => "Приёмник",
        Key::AudioListenerTarget => "Куда передавать",
        Key::AudioNoTarget => "Не выбран",
        Key::AudioGroup => "ID группы (32 шестнадцатеричных символа)",
        Key::AudioInvalidGroup => "Введите 32 шестнадцатеричных символа или оставьте поле пустым для автоматической группы.",
        Key::AudioMode => "Режим смешивания",
        Key::AudioMixAll => "Смешивать все источники",
        Key::AudioFollowFocus => "Следовать за фокусом ввода",
        Key::AudioProfile => "Профиль сети",
        Key::AudioEthernet => "Ethernet",
        Key::AudioWifi => "Wi-Fi",
        Key::AudioDevices => "Аудиоустройства",
        Key::AudioOutputDevice => "Устройство вывода",
        Key::AudioCaptureDevice => "Устройство захвата системного звука",
        Key::AudioMicDevice => "Устройство микрофона",
        Key::AudioDefaultDevice => "Системное по умолчанию",
        Key::AudioDefaultCapture => "Захват системы по умолчанию",
        Key::AudioDeviceMissing => "Выбранное устройство недоступно",
        Key::AudioDeviceListIncomplete => "Список устройств неполный. Обновите его перед выбором отсутствующего устройства.",
        Key::AudioRefreshDevices => "Обновить устройства",
        Key::AudioOutputFallback => "Разрешить переход на вывод по умолчанию",
        Key::AudioResume => "Возобновлять системный звук после переподключения",
        Key::AudioUdpPort => "Порт UDP",
        Key::AudioDebounce => "Задержка фокуса (мс)",
        Key::AudioRamp => "Плавный переход (мс)",
        Key::AudioBackgroundGain => "Уровень фона (дБ)",
        Key::AudioBackgroundMute => "Отключать фоновые источники",
        Key::AudioPermissions => "Компьютеры",
        Key::AudioPermissionHint => "Общее разрешение действует для доверенных компьютеров. Явный запрет важнее него. Управление плеером и микрофоном разрешается отдельно.",
        Key::AudioSendPermission => "Разрешить отправку системного звука",
        Key::AudioReceivePermission => "Разрешить приём системного звука",
        Key::AudioMicSendPermission => "Разрешить передачу микрофона (недоступно)",
        Key::AudioMicReceivePermission => "Разрешить приём микрофона (недоступно)",
        Key::AudioMicControlPermission => "Разрешить удалённое управление микрофоном и PTT",
        Key::AudioMediaPermission => "Разрешить удалённое управление воспроизведением",
        Key::AudioPeerVolume => "Громкость приёма на этом компьютере (%)",
        Key::AudioRemovePeer => "Удалить разрешения аудио",
        Key::AudioNoPeers => "Нет доверенных удалённых компьютеров. Сначала выполните сопряжение.",
        Key::AudioUntrustedPeer => "Сохранённый компьютер больше не доверенный; удалите его разрешения.",
        Key::AudioStart => "Запустить системный звук",
        Key::AudioStopSystem => "Остановить системный звук",
        Key::AudioMicrophone => "Микрофон",
        Key::AudioMicControl => "Включить управление устройством микрофона",
        Key::AudioMicPrivacy => "Управление микрофоном может изменить его состояние во всех приложениях. Выбор цели не включает микрофон и не даёт разрешения.",
        Key::AudioMicStreamingDeferred => "Передача микрофона и виртуальная маршрутизация недоступны в этой версии. Эти элементы не передают звук микрофона.",
        Key::AudioAllowDefaultMic => "Разрешить изменения микрофона по умолчанию",
        Key::AudioMicSavedMute => "Сохранять микрофон выключенным в настройке",
        Key::AudioPttEnabled => "Включить «нажми, чтобы говорить»",
        Key::AudioPttHotkey => "Сочетание клавиш PTT",
        Key::AudioPttTarget => "Закреплённая доверенная цель микрофона",
        Key::AudioPttPress => "Удерживать для разговора",
        Key::AudioMicStreaming => "Передача микрофона — недоступна",
        Key::AudioExperimentalAcknowledged => "Согласие на экспериментальную передачу — недоступно",
        Key::AudioVirtualDevice => "Виртуальный микрофон — недоступен",
        Key::AudioPttRelease => "Сбросить все PTT",
        Key::AudioPttReleaseHint => "Аварийно закрыть все удержания GUI и горячих клавиш. Удерживаемую клавишу нужно отпустить и нажать снова. Явно включённый микрофон остаётся включённым.",
        Key::AudioMicMute => "Выключить микрофон",
        Key::AudioMicUnmute => "Включить микрофон",
        Key::AudioDiagnostics => "Звук",
        Key::AudioWaiting => "Ожидание состояния аудио; управление недоступно.",
        Key::AudioPending => "Запрос выполняется; ожидается ответ службы.",
        Key::AudioRefresh => "Обновить состояние аудио",
        Key::AudioApply => "Применить настройку аудио",
        Key::AudioDraftHint => "Изменения — черновик. Только состояние службы подтверждает активацию.",
        Key::AudioDiscard => "Отбросить изменения",
        Key::AudioGainPending => "{desired}% выбрано · {confirmed}% подтверждено",
        Key::GuiQueueFull => "Очередь запросов заполнена. Подождите ответа службы и повторите действие.",
        Key::AudioUnsaved => "Есть изменения · Закрытие сохраняет черновик",
        Key::AudioInvalidNumber => "Введите целое число от {min} до {max}.",
        Key::RenameComputer => "Переименовать",
        Key::RenameComputerHint => "Дважды нажмите на имя. Enter — сохранить, Esc — отменить.",
        Key::ComputerName => "Имя компьютера",
        Key::InvalidComputerName => "Введите от 1 до 32 символов без скрытых знаков и повторных пробелов.",
        Key::ComputerRenamed => "Имя компьютера изменено",
        Key::LanChoiceChanged => "Сеть изменилась. Обновите список и выберите нужный адрес ещё раз.",
        Key::LanCheckFailed => "Не удалось проверить адреса. Обновите список.",
        Key::ScanningNetworks => "Проверяем сетевые адаптеры…",
        Key::ServiceRestarted => "Служба перезапущена",
        Key::AddressSavedServiceRestarted => "Адрес сохранён, служба перезапущена",
        Key::ClipboardPortWaiting => "Не удалось открыть порт общего буфера. Закройте другие копии Bifrost. Повторим автоматически.",
        Key::NetworkWaiting => "Ожидаем подключения к сети",
        Key::SelectedNetworkWaiting => "Выбранная сеть недоступна. Bifrost подключится сам, когда она появится. Для другой сети выберите адрес в настройках.",
        Key::NetworkPortBusy => "Этот компьютер пока не принимает подключения. Bifrost попробует снова. Проверьте адрес в настройках и закройте другие копии Bifrost.",
        Key::VideoTitle => "Время перехода по записи",
        Key::VideoHelp => "Снимите мышь и оба экрана одним планом. Для каждого перехода посчитайте кадры от движения мыши у края до первого движения указателя на другом экране.",
        Key::VideoRate => "Частота съёмки, кадров/с",
        Key::VideoGaps => "Интервалы в кадрах через пробел",
        Key::VideoGoal => "Цель для проводной сети: 95 % переходов за 30 мс или быстрее. Время ответа сети (RTT) этого не измеряет.",
        Key::VideoBadRate => "Укажите частоту съёмки от 1 до 10 000 кадров/с, не скорость воспроизведения.",
        Key::VideoBadInput => "Введите до 256 целых чисел от нуля, по одному на переход. Разделяйте их пробелами.",
        Key::VideoMore => "Переходов: {}. Для расчёта p95 нужно хотя бы 20.",
        Key::VideoResult => "Переходов: {} · p95 ≈ {} мс",
        Key::VideoSpread => "С учётом шага съёмки: {}–{} мс. Это не учитывает ошибки при выборе кадра.",
        Key::VideoIntersects => "Диапазон пересекает 30 мс. Для точного сравнения нужна более частая съёмка.",
        Key::VideoClear => "Очистить замеры",
        Key::WorkdayTitle => "Рабочий день",
        Key::WorkdayHelp => "Отслеживайте переходы с этого компьютера. Случайные переходы и залипания отмечаете вы. Счётчики остаются здесь до очистки или остановки службы.",
        Key::WorkdayBegin => "Начать отсчёт",
        Key::WorkdayFinish => "Завершить отсчёт",
        Key::WorkdayClear => "Очистить результат",
        Key::WorkdayLive => "Идёт отсчёт · {} мин",
        Key::WorkdayFinished => "Отсчёт завершён · {} мин",
        Key::WorkdayTotal => "Переходов через край: {}",
        Key::WorkdayUnwanted => "Случайных: {}",
        Key::WorkdayStuck => "Залипаний: {}",
        Key::WorkdayMark => "Случайный переход",
        Key::WorkdayMarkStuck => "Залипла клавиша",
        Key::WorkdayUndo => "Отменить отметку",
        Key::WorkdayUndoCrossing => "Убрать отметку о случайном переходе",
        Key::WorkdayUndoStuck => "Убрать отметку о залипании",
        Key::WorkdayNote => "Отметки можно исправить до завершения отсчёта. Случайный переход можно отметить и в трее.",
        Key::WorkdayStale => "Счётчики уже изменились. Проверьте числа и повторите действие.",
        Key::ClipboardWithLink => "Буфер: ссылка",
        Key::IncomingWebLink => "Входящая ссылка",
        Key::LinkTargetName => "Открыть на {}",
        Key::LinkOpenOn => "Открыть на…",
        Key::LinkInvitation => "{} предлагает открыть ссылку",
        Key::LinkReview => "Проверить ссылку",
        Key::LinkSendTo => "Получатель: {}",
        Key::LinkAsk => "Отправить ссылку",
        Key::LinkOpenHere => "Открыть в браузере",
        Key::LinkNeedsLocal => "Сначала верните ввод на этот компьютер.",
        Key::LinkCopyHint => "Ссылка заменит текст в буфере получателя. Для запуска браузера её нужно подтвердить на том компьютере.",
        Key::LinkTrustHint => "Проверьте адрес. Открывайте ссылку только если доверяете сайту.",
        Key::LinkInvalid => "Нужна одна ссылка http:// или https:// до 2048 байт, без пробелов, логина и пароля.",
        Key::LinkExpired => "Ссылка уже недоступна. Запросите её ещё раз.",
        Key::LinkUnavailable => "Не удалось передать ссылку. Проверьте соединение и общий буфер на обоих компьютерах.",
        Key::LinkSent => "Ссылка скопирована на другой компьютер. Открытие подтверждается там.",
        Key::LinkDeclined => "Ссылка не открыта. Текст остался в буфере.",
        Key::LinkChecking => "Проверяем ссылку…",
        Key::LinkOpening => "Передаём ссылку системе…",
        Key::LinkHandedOff => "Система приняла ссылку для открытия.",
        Key::LinkLaunchFailed => "Не удалось открыть браузер. Скопируйте ссылку и откройте её вручную.",
        Key::AlertLink => "Получена ссылка. Проверьте её в разделе «Буфер обмена».",
        Key::EditingShortcuts => "Сочетания для компьютера",
        Key::EditingChoose => "Выберите компьютер, чтобы настроить копирование, вставку и повтор действия.",
        Key::EditingHelp => "Слева — что вы нажимаете, справа — что получает компьютер. Настройки действуют со следующего перехода. Местные сочетания Bifrost важнее.",
        Key::EditingPaste => "Вставить",
        Key::EditingRedo => "Повторить действие",
        Key::EditingKeep => "Как есть",
        Key::EditingUnsupported => "Обновите Bifrost, чтобы изменить эти сочетания.",
        Key::EditingConflict => "Сочетание занято Bifrost. Конфликтующая замена не действует. Выберите другое сочетание или сбросьте замену.",
        Key::EditingSaved => "Сочетания сохранены. Настройки вступят в силу со следующего перехода.",
        Key::AppCrossings => "Переходы по приложениям",
        Key::AppPolicyHelp => "Для активного приложения на этом компьютере. Блокировка действует на всех краях. Другие режимы — только на свободных. Игровой режим и защищённые зоны остаются в силе.",
        Key::AppNotDetected => "Сейчас система не сообщает активное приложение. Правила экранов продолжают работать.",
        Key::AppIdentifier => "Имя приложения без пути (exe или WM_CLASS)",
        Key::AppUseLast => "Из последнего окна",
        Key::AppBadName => "Введите имя до 128 байт, без пути и шаблонов.",
        Key::AppEdgeLimit => "Можно сохранить 16 приложений. Удалите ненужное правило.",
        Key::AppEdgeSaved => "Правила для приложений сохранены.",
        Key::AlertInput => "Ввод остановлен. Откройте «Диагностику» в Bifrost, чтобы восстановить управление.",
        Key::AlertPairing => "Запрос на сопряжение. Откройте Bifrost, чтобы проверить компьютер.",
        Key::AlertFile => "Вам предлагают файл. Откройте «Файлы» в Bifrost, чтобы принять или отклонить его.",
        Key::WorkspaceProfiles => "Профили",
        Key::ProfileSubtitle => "схема экранов и настройки для каждого рабочего места",
        Key::ProfileNew => "Сохранить текущие настройки",
        Key::ProfileName => "Название профиля",
        Key::ProfileSave => "Сохранить профиль",
        Key::ProfilePreview => "Посмотреть",
        Key::ProfileSaved => "Профиль сохранён на этом компьютере.",
        Key::ProfileApplied => "Профиль применён. Источник управления не изменился.",
        Key::ProfileUndo => "Отменить применение",
        Key::ProfileApplying => "Проверяем результат на этом компьютере…",
        Key::ProfileBusy => "Дождитесь подключения и сохранения текущих настроек.",
        Key::ProfileScreensChanged => "Нужен тот же набор компьютеров и экранов. Проверьте подключения.",
        Key::ProfileStale => "Схема или настройки изменились. Откройте предпросмотр заново.",
        Key::ProfilePartial => "Не все изменения подтверждены. Проверьте схему и настройки перед повтором.",
        Key::ProfileAudioSkipped => "Профиль применён без регулировки неактивных или заглушённых источников.",
        Key::ProfileWriteFailed => "Не удалось сохранить изменения. Проверьте доступ к настройкам и повторите.",
        Key::ProfilesUnreadable => "Файл профилей повреждён или создан другой версией. Он не изменён.",
        Key::ProfileBookChanged => "Список профилей изменился. Откройте окно Bifrost заново.",
        Key::ProfileNameRequired => "Введите название от 1 до 32 символов.",
        Key::ProfileExists => "Такое название уже есть. Выберите другое.",
        Key::ProfilesFull => "Нет места для нового профиля. Удалите ненужный профиль.",
        Key::ProfileTooLarge => "Схема слишком велика для применения. Уменьшите число переходов.",
        Key::ProfileRemove => "Удалить профиль «{}»? Текущая схема останется прежней.",
        Key::ProfilePrivacy => "Схема станет общей. Скорость мыши, правила переходов, громкость и оформление меняются только здесь. Разрешения не меняются.",
        Key::ProfilePreferred => "Управление: {}. Это подсказка, а не переключение.",
        Key::ProfileSummary => "Экранов: {} · переходов: {} · {}",
        Key::ProfilePointer => "{}: мышь {} %, прокрутка {} %",
        Key::ProfileVolume => "{}: громкость {} % при активном воспроизведении",
        Key::ProfileMatch => "Для этих экранов есть профиль «{}»",
        Key::ProfileBefore => "Сейчас",
        Key::ProfileAfter => "После применения",
        Key::ProfileLibrary => "На этом компьютере",
        Key::ProfileEmpty => "Сохраните схему для дома, работы или док-станции. При подключении тех же экранов Bifrost предложит её вернуть.",
        Key::ProfileSample => "Дом",
        Key::DragSavedFile => "Перетащите имя файла в нужную папку, чтобы скопировать его.",
        Key::DragFileCancelled => "Копирование не подтверждено. Исходный файл остался в папке приёма.",
        Key::FromFileClipboard => "Из буфера",
        Key::CopyReceivedFile => "Скопировать файл",
        Key::FileNotCopied => "Скопируйте один файл, не вырезая его. Защищённые файлы и текстовые пути не принимаются.",
        Key::FileCopyFailed => "Не удалось скопировать файл. Откройте папку и скопируйте его оттуда.",
        Key::FileCopyConfirmed => "Файл в буфере. Перейдите в нужную папку и нажмите Ctrl+V.",
        Key::EnableFiles => "Включить на этом компьютере",
        Key::DisableFiles => "Отключить обмен",
        Key::Files => "Файлы",
        Key::FileSubtitle => "один файл за раз, до 512 МиБ",
        Key::FilePermission => "Обмен файлами",
        Key::FilePolicy => "Включите на обоих компьютерах. Каждый файл нужно принять отдельно. Общий буфер не требуется.",
        Key::FileWaitingHere => "Входящий файл",
        Key::FileRecipient => "Получатель",
        Key::FileSender => "Отправитель",
        Key::FilePeerUnknown => "Нет связи с отправителем",
        Key::FileToSend => "Файл",
        Key::FileOffline => "Компьютер не в сети. Дождитесь подключения.",
        Key::FilePeerOff => "На этом компьютере включите обмен файлами или обновите Bifrost.",
        Key::ChooseFile => "Выбрать файл",
        Key::FilePath => "Путь к файлу",
        Key::FileGoingTo => "Получатель: {}",
        Key::FileDropHint => "Можно перетащить файл на экран компьютера на карте. Перед отправкой проверьте получателя.",
        Key::FilePickWayland => "В Wayland выберите файл кнопкой или укажите путь. Перетаскивание на карту недоступно.",
        Key::SendFile => "Отправить файл",
        Key::FilePreparing => "Проверяем файл…",
        Key::FileWaiting => "Ждём решения получателя…",
        Key::FileIncoming => "Принять файл?",
        Key::FileOpening => "Проверяем папку для сохранения…",
        Key::FileSending => "Отправляем…",
        Key::FileReceiving => "Получаем…",
        Key::FileConfirming => "Ждём подтверждения сохранения…",
        Key::FileSent => "Получатель сохранил файл.",
        Key::FileSaved => "Файл сохранён.",
        Key::FileDeclined => "Получатель отклонил файл.",
        Key::FileInbox => "Папка «received» в Bifrost. Существующие файлы не заменяются.",
        Key::FileBytesProgress => "{} из {} байт · {}%",
        Key::FileBytes => "Размер: {} байт",
        Key::FileDecline => "Отклонить",
        Key::FileAccept => "Принять и сохранить",
        Key::OpenReceivedFolder => "Открыть папку",
        Key::FilePicking => "Выбор файла…",
        Key::FileOneOnly => "Выберите один обычный файл, не папку.",
        Key::PickerUnavailable => "Не удалось открыть окно выбора. Укажите полный путь к файлу.",
        Key::InboxUnavailable => "Не удалось открыть папку полученных файлов. Проверьте права доступа.",
        Key::FilesOff => "Сначала включите обмен файлами на этом компьютере.",
        Key::FileNameRejected => "Нужен полный путь к обычному файлу. Выберите более короткое имя без служебных символов и ярлыков.",
        Key::FileSourceFailed => "Не удалось прочитать файл. Проверьте доступ и выберите обычный файл, не ссылку.",
        Key::FileChanged => "Файл изменился во время передачи. Сохраните изменения и отправьте заново.",
        Key::FileLimit => "Файл больше 512 МиБ или папка заполнена. Освободите место: не более 128 файлов и 1 ГиБ.",
        Key::FileDisk => "Не удалось безопасно сохранить файл. Проверьте права и свободное место в папке.",
        Key::FileExists => "Файл с таким именем уже есть. Переместите его или попросите другое имя.",
        Key::FilePeerExists => "У получателя уже есть файл с таким именем. Переименуйте файл и отправьте снова.",
        Key::FilePeerLimit => "Папка у получателя заполнена. Попросите освободить место.",
        Key::FilePeerFailed => "Передача прервалась на другом компьютере. Проверьте сообщение там.",
        Key::FileUnknown => "Нет подтверждения. Перед повторной отправкой проверьте папку у получателя.",
        Key::FileStale => "Передача уже завершилась или изменилась. Проверьте её состояние.",
        Key::FileTimeout => "Время ожидания истекло. Проверьте связь и повторите отправку.",
        Key::FileBusy => "Компьютер занят. Дождитесь завершения передачи и повторите попытку.",
        Key::FileUnavailable => "Подключите второй компьютер и включите обмен файлами на обоих.",
        Key::FileCancelled => "Передача отменена.",
        Key::FileSettingsFailed => "Не удалось сохранить разрешение. Проверьте настройки и попробуйте снова.",
        Key::FileNetwork => "Нет связи для передачи файла. Проверьте сеть и разрешения брандмауэра.",
        Key::InputLanguage => "Язык ввода",
        Key::SeparateLanguages => "Раздельно",
        Key::IndicateLanguage => "Различия",
        Key::ShareLanguage => "Общий",
        Key::ShareLockState => "Согласовать Caps Lock и Num Lock",
        Key::SeparateLanguagesHelp => "На каждом компьютере остаётся его раскладка.",
        Key::IndicateLanguageHelp => "При переходе на другой язык ненадолго появится RU или EN. Включите на обоих компьютерах.",
        Key::ShareLanguageHelp => "Выберите «Общий» на обоих компьютерах. Если сменить язык не удастся, останется местная раскладка.",
        Key::KwinLanguageHelp => "На обоих компьютерах нужен общий язык. В KDE нужна глобальная раскладка, не отдельная для каждого окна.",
        Key::LanguageUnavailable => "Здесь Bifrost не может проверить раскладку. Переключайте язык как обычно.",
        Key::ActivitySource => "Управление",
        Key::ActivityManual => "Вручную",
        Key::ActivityAuto => "По активности",
        Key::ActivityHelp => "Чтобы управлять с этого компьютера, нажмите и отпустите клавишу, щёлкните мышью или сдвиньте указатель. Включите режим отдельно на каждом компьютере.",
        Key::ActivityBlocked => "Здесь нельзя отличить местный ввод или нет права управления. Используйте ручное переключение.",
        Key::QuickClipboard => "Быстрый буфер",
        Key::QuickClipboardUse => "Стрелки — выбор. Enter — текст без форматирования в буфер. Вставьте в нужном окне.",
        Key::QuickClipboardOffline => "Запустите Bifrost, чтобы открыть историю этого компьютера.",
        Key::QuickClipboardLoading => "Загружаем историю…",
        Key::ClipboardSendProgress => "Передаём текст. Ждём ответа второго компьютера…",
        Key::ClipboardCopyProgress => "Записываем текст в местный буфер…",
        Key::FindClipboard => "Поиск по тексту или компьютеру",
        Key::ClipboardSearching => "Ищем в истории…",
        Key::ClipboardNothingFound => "Ничего не найдено. Измените запрос.",
        Key::ClipboardSearchFailed => "Не удалось выполнить поиск. Попробуйте ещё раз.",
        Key::ClipboardTargetUnavailable => "компьютер не в сети или пара удалена. Проверьте подключение.",
        Key::ClipboardTargetTimeout => "нет подтверждения. Проверьте буфер на другом компьютере.",
        Key::ClipboardTargetFailed => "проверьте соединение и включите общий буфер на обоих компьютерах.",
        Key::FindClipboardReset => "Сбросить поиск",
        Key::PauseClipboard => "Приостановить обмен",
        Key::PauseClipboardFor => "Пауза буфера на {} мин",
        Key::ResumeClipboard => "Возобновить обмен",
        Key::ClipboardPaused => "Обмен приостановлен. Осталось {} мин.",
        Key::ClipboardPauseNote => "История доступна здесь. Новые копии не передаются. Перезапуск службы завершит паузу.",
        Key::ClipboardResumeFailed => "Не удалось возобновить обмен. Проверьте адрес и порт в диагностике и повторите попытку.",
        Key::ClipboardPauseRetry => "Обмен приостановлен. Возобновите его, чтобы отправить текст.",
        Key::ClipboardCopyQueued => "Текст передан службе. Эта версия не подтверждает запись в буфер.",
        Key::ClipboardCopyFailed => "Система не приняла текст. Закройте приложение, занявшее буфер, и повторите попытку.",
        Key::ClipboardCopySuperseded => "Более новая копия заменила эту запись. Выберите текст ещё раз.",
        Key::ClipboardCopyTimeout => "Нет подтверждения записи. Проверьте буфер перед вставкой.",
        Key::ClipboardHistoryMissing => "Записи уже нет в истории. Выберите другую.",
        Key::ZoomInMap => "Увеличить карту",
        Key::ZoomOutMap => "Уменьшить карту",
        Key::BridgeFromTo => "Переход между экранами: {} и {}",
        Key::MapScreenLabel => "{} · экран {} · {}",
        Key::MapScreenHelp => "Enter — свойства. Стрелки перемещают компьютер, Shift увеличивает шаг.",
        Key::NoticeDismiss => "Скрыть сообщение: {}",
        Key::ChooseDiscovered => "Подключиться к {}",
        Key::FirstRunHint => "Откройте Bifrost на втором компьютере в той же локальной сети.",
        Key::GuideFind => "Подключите второй компьютер",
        Key::GuideFindHint => "Откройте Bifrost на обоих компьютерах в одной локальной сети. Выберите второй компьютер ниже.",
        Key::GuideManual => "Ввести адрес вручную",
        Key::GuideNearby => "К списку компьютеров",
        Key::GuideRequest => "Запрос на подключение",
        Key::GuideAcceptHint => "Принятие запроса не даёт доступ. Сначала нужно сравнить коды.",
        Key::GuideCompare => "Сверьте шесть цифр",
        Key::GuideCompareHint => "Сравните коды на двух экранах. Если они совпадают, подтвердите на обоих компьютерах. Если нет — выберите «Нет».",
        Key::GuideWaiting => "Дождитесь подтверждения на втором компьютере",
        Key::GuideSideHelp => "Выберите сторону относительно этого экрана. Позже расположение можно изменить на карте.",
        Key::GuideWaitingForPeer => "Пара сохранена. Дождитесь подключения второго компьютера и его экранов.",
        Key::GuideOtherControls => "Продолжите на компьютере, который управляет вводом, или заберите управление здесь.",
        Key::GuideChooseAgain => "Изменить сторону",
        Key::GuideWaitLayout => "Сохраняем расположение экранов…",
        Key::GuideCheck => "Проверить переход",
        Key::GuideCheckHelp => "Проведите мышью туда и обратно, чтобы проверить соединение. Расположение экранов не изменится.",
        Key::GuideOut => "Перейдите на другой экран",
        Key::GuideLeaveLeft => "Ведите указатель через левый край к компьютеру «{}».",
        Key::GuideLeaveRight => "Ведите указатель через правый край к компьютеру «{}».",
        Key::GuideLeaveTop => "Ведите указатель через верхний край к компьютеру «{}».",
        Key::GuideLeaveBottom => "Ведите указатель через нижний край к компьютеру «{}».",
        Key::GuideReturn => "Теперь вернитесь",
        Key::GuideCheckTime => "Осталось {} с. Возврат кнопкой или сочетанием клавиш не засчитывается.",
        Key::GuideCompleted => "Переход туда и обратно работает",
        Key::GuideOptional => "Можно продолжить работу или отдельно настроить общий буфер, звук и запуск при входе.",
        Key::GuideSkip => "Перейти к карте",
        Key::GuideStep => "Шаг {} из 4",
        Key::GuideControls => "Принимайте ввод здесь. Чтобы передавать его, продолжите на другом компьютере.",
        Key::GuideConnection => "Настройка подключения",
        Key::GuideWaitAccess => "Сначала восстановите доступ к клавиатуре и мыши.",
        Key::GuideStartCheck => "Начать проверку",
        Key::GuideNeedsPeer => "Второй компьютер",
        Key::AdviceOffline => "{} не в сети. Перейти туда пока нельзя. Bifrost попробует подключиться автоматически.",
        Key::AdviceUnpaired => "{} не отвечает. Проверьте, осталась ли пара на втором компьютере.",
        Key::AdviceInput => "Не удалось восстановить ввод. Чтобы снова управлять компьютерами, перезапустите обработку ввода.",
        Key::AdvicePortalDenied => "Рабочий стол не разрешил удалённое управление. Проверьте разрешения и повторите запуск ввода.",
        Key::AdvicePortalWaiting => "Рабочий стол запрашивает доступ для удалённого управления. Проверьте запрос на этом экране.",
        Key::AdvicePortalMissing => "Рабочий стол не предоставляет доступ к вводу. Войдите в сеанс с поддержкой удалённого управления.",
        Key::AdviceReceiveOnly => "Этот компьютер может принимать управление, но не передавать его. Используйте мышь и клавиатуру другого компьютера.",
        Key::AdviceNoCapture => "Нельзя передавать ввод с этого компьютера. Проверьте разрешения клавиатуры и мыши.",
        Key::AdviceNoInject => "Этот компьютер не принимает ввод. Разрешите удалённое управление на нём.",
        Key::AdviceControl => "Сейчас управление у другого компьютера. Чтобы перейти с этого экрана, заберите управление.",
        Key::AdviceEmergency => "Аварийное сочетание недоступно. Для возврата используйте мышь. Попробуйте другое сочетание.",
        Key::AdviceGuard => "Переходы через край приостановлены. Выберите компьютер в трее или измените игровой режим.",
        Key::AdviceFullscreen => "Переходы приостановлены из-за полноэкранного приложения. Выйдите из полноэкранного режима или переключитесь через трей.",
        Key::AdviceRetry => "Переход не удался. Проверьте разрешения другого компьютера, отведите указатель от края и попробуйте снова.",
        Key::AdviceLocalClipboard => "Общий буфер выключен здесь. Для обмена включите его на обоих компьютерах.",
        Key::AdviceClipMissing => "Общий буфер недоступен в этом сеансе. Проверьте разрешения рабочего стола.",
        Key::AdviceNoLink => "Экраны не соединены. Выберите, где находится второй компьютер, чтобы настроить переход.",
        Key::AdviceWaitForScreen => "Не видно одного из экранов. Проверьте, включён ли он. Переход восстановится, когда появится экран.",
        Key::AdviceEnableBridge => "Переход между экранами выключен. Выберите мост на карте, чтобы включить его снова.",
        Key::AdviceSide => "Где находится {}?",
        Key::AdviceMap => "Открыть карту",
        Key::AdviceNoRoute => "Экраны не соединены. На карте поставьте их рядом, чтобы настроить переход.",
        Key::CheckComputer => "Проверить этот компьютер",
        Key::ScanBusy => "Идёт проверка…",
        Key::ScanHelp => "Проверка не меняет настройки и не запрашивает доступ к клавиатуре и мыши.",
        Key::ScanNotReady => "Проверку не удалось завершить. Повторите её. Если ошибка останется, перезапустите Bifrost.",
        Key::LastScan => "Последняя проверка",
        Key::ScanCount => "Пройдено: {} · Пропущено: {} · Требуют внимания: {}",
        Key::ScanDetails => "Все результаты и технические данные",
        Key::ScanUndecided => "Не удалось получить ответ. Проверьте ещё раз после запуска службы.",
        Key::ScanSession => "Управление может быть недоступно. Запустите Bifrost в графическом сеансе с поддержкой устройств ввода.",
        Key::ScanPermissions => "Часть действий с вводом недоступна. Проверьте разрешения удалённого управления в настройках рабочего стола.",
        Key::ScanPorts => "Один из сетевых каналов недоступен. Проверьте адрес в настройках и закройте другие программы, занявшие тот же порт.",
        Key::ScanClock => "Из-за неверного времени возможны сбои подключения. Проверьте часы компьютера.",
        Key::ScanTray => "Значок может быть недоступен. Откройте Bifrost через меню приложений.",
        Key::ScanUpdateKey => "Нельзя проверить обновления. Переустановите Bifrost из официального источника.",
        Key::ScanPrivate => "Не удалось подтвердить безопасность сохранённых данных. Проверьте права на файлы профиля. Не отправляйте их другим людям.",
        Key::ScanConfig => "Не все настройки удалось прочитать. Проверьте профиль и резервную копию перед изменениями.",
        Key::ScanDetailsHint => "Откройте подробности, чтобы узнать причину и проверить доступ к данным приложения.",
        Key::ReduceMotion => "Уменьшить движение",
        Key::SystemReducesMotion => "В системе включено уменьшение движения.",
        Key::SystemTheme => "Как в системе",
        Key::EdgesPaused => "Переходы на паузе · {} мин",
        Key::PauseCrossings => "Пауза переходов",
        Key::PauseCrossingsFor => "Пауза переходов на {} мин",
        Key::ResumeCrossings => "Возобновить переходы",
        Key::ResumeCrossingsHint => "Ручное переключение и возврат доступны. После паузы снова действуют правила краёв и игровой режим.",
        Key::QuitDesktop => "Выйти из Bifrost",
        Key::QuitDesktopHint => "Закрывает окно и трей, останавливает ввод и звук на этом компьютере. Закрытие окна крестиком не останавливает службу.",
        Key::PauseBlocksTrial => "Сначала возобновите переходы через трей или настройки.",
        Key::BridgeDesktop => "{} ↔ {}\nПо краям рабочих столов. Участки перехода определяются автоматически.",
        Key::RenameNotSaved => "Имя не сохранено. Проверьте доступ к настройкам и повторите попытку.",
        Key::SettingsBusy => "Настройка занята в другом окне или ещё сохраняется. Повторите попытку через несколько секунд.",
        Key::PreferenceNotSaved => "Настройки не сохранены. Проверьте, есть ли место на диске и право записи, и повторите попытку.",
        Key::PointerSpeed => "Скорость указателя",
        Key::PointerSlower => "Медленнее",
        Key::PointerFaster => "Быстрее",
        Key::PointerRulerHint => "Проведите мышью вдоль шкалы. Сверху — исходное движение, снизу — с выбранной скоростью, без поправки на размер экрана.",
        Key::MatchPointerDistance => "Учитывать размер экранов",
        Key::MatchPointerHint => "Курсор проходит примерно то же расстояние в сантиметрах. Если размер неизвестен, работает только ползунок.",
        Key::ScrollOptions => "Прокрутка",
        Key::ScrollSpeed => "Скорость прокрутки",
        Key::ReverseVertical => "Обратить по вертикали",
        Key::ReverseHorizontal => "Обратить по горизонтали",
        Key::PointerTrial => "Проба: ещё {} с. Затем вернутся прежние настройки.",
        Key::PointerOffline => "Для пробы подключите компьютер и возьмите управление здесь.",
        Key::PointerRange => "Скорость вне диапазона. Сбросьте настройку и попробуйте снова.",
        Key::PointerSaved => "Скорость и прокрутка сохранены для этого компьютера.",
        Key::PointerReverted => "Прежние настройки мыши восстановлены.",
        Key::PointerTryActive => "Переведите мышь на выбранный компьютер. На пробу есть 45 секунд.",
        Key::EnablePeerClipboard => "Включите общий буфер на компьютере «{}».",
        Key::CoreRestartForTools => "Перезапустите Bifrost, чтобы окно и служба работали на одной версии.",
        Key::DisplayProperties => "Свойства экрана",
        Key::AlignTransition => "Настроить переход",
        Key::AlignHelp => "Перетащите метки к точкам, где должен проходить курсор. Для точной настройки используйте стрелки.",
        Key::AlignMeasured => "Длина перехода учитывает физические размеры обоих экранов.",
        Key::AlignEstimated => "Размер одного из экранов неизвестен. Сопоставляем доли края. При желании укажите диагональ в свойствах экрана.",
        Key::AlignDesktop => "После сохранения переход будет привязан к этим экранам, а не ко всему рабочему столу.",
        Key::TryTransition => "Попробовать",
        Key::UndoTrial => "Отменить пробу",
        Key::Readjust => "Подправить",
        Key::KeepTrial => "Сохранить переход",
        Key::TrialTime => "До отмены: {} с",
        Key::TrialReady => "Проведите мышью через отмеченный край на другой экран.",
        Key::TrialAway => "Курсор на другом экране. Теперь вернитесь через тот же край.",
        Key::TrialReturned => "Переход туда и обратно сработал. Курсор появляется в нужном месте?",
        Key::TrialExpired => "Время пробы истекло. Прежний переход восстановлен. Можно попробовать ещё раз.",
        Key::TrialEnded => "Проба остановлена. Проверьте подключение и расположение экранов, затем начните заново.",
        Key::TrialUndone => "Прежний переход восстановлен",
        Key::TrialBusy => "Завершите другую пробу или дождитесь сохранения карты.",
        Key::TrialNoLink => "Для пробы нужен действующий двусторонний переход. Подключите оба экрана и проверьте мост на карте.",
        Key::TrialDesktopSplit => "Мост соединяет рабочие столы с несколькими экранами. Сначала расположите нужную пару рядом на карте.",
        Key::TrialOtherPair => "Начните настройку на одном из двух соединённых компьютеров.",
        Key::TrialSpan => "Не хватает места для перехода. Сдвиньте метки ближе к середине, подальше от соседних мостов.",
        Key::TrialBlocked => "Верните управление на этот компьютер и убедитесь, что переходы не приостановлены.",
        Key::ShowGuides => "Показать метки на экранах",
        Key::GuidesUnavailable => "Оба экрана не подтвердили показ. Настройте метки здесь и проверьте переход мышью.",
        Key::GuideHereUnavailable => "Здесь метка недоступна. Настройте её на схеме и проверьте переход мышью.",
        Key::GuidePeerUnavailable => "Второй экран не подтвердил показ. Проверьте версию Bifrost и эффекты края на нём.",
        Key::FindCursor => "Найти курсор",
        Key::CursorUnavailable => "Не удалось подсветить курсор. Проверьте связь. На Wayland система может скрывать его положение.",
        Key::LocatedCursor => "Курсор подсвечен",
        Key::NoKeyAssigned => "Не назначено",
        Key::DisableShortcut => "Отключить",
        Key::AudioSharing => "Передача системного звука на",
        Key::AudioReceiving => "Приём системного звука от",
        Key::AudioSystemCaptureActive => "Захват системного звука активен",
        Key::AudioSystemCaptureInactive => "Захват системного звука неактивен",
        Key::AudioSendingUnknown => "Состояние передачи системного звука неизвестно для",
        Key::AudioNotSending => "Системный звук не передаётся на",
        Key::AudioMicControlActive => "Управление микрофоном активно",
        Key::AudioMicCaptureActive => "Захват микрофона активен",
        Key::AudioMicMuted => "Микрофон выключен",
        Key::AudioMicNotMuted => "Микрофон не выключен",
        Key::AudioPttPressed => "PTT нажата",
        Key::AudioNativePttArmed => "Глобальная PTT готова к новому нажатию",
        Key::AudioNativePttNeedsRelease => "Глобальная PTT ещё не готова",
        Key::AudioNativePttArmHint => "Отпустите клавишу PTT, затем нажмите снова для разговора. При необходимости нажмите и отпустите её один раз для подготовки. В Windows нужна основная клавиша настроенного сочетания, не модификатор.",
        Key::AudioNativePttUnavailable => "Глобальная PTT недоступна",
        Key::AudioNativePttUnknown => "Готовность глобальной PTT неизвестна",
        Key::AudioNativePttHostClockUnavailable => "Глобальная PTT недоступна: часы системы недоступны",
        Key::AudioNativePttPortalFreshnessUnverifiable => "Глобальная PTT недоступна: портал горячих клавиш доступен, но свежесть событий проверить невозможно",
        Key::AudioNativePttRegistrationUnavailable => "Глобальная PTT недоступна: не удалось зарегистрировать сочетание клавиш",
        Key::AudioIdle => "Нет активных сеансов системного звука",
        Key::AudioStateIdle => "Неактивен",
        Key::AudioStateConsent => "Ожидание согласия",
        Key::AudioStatePreparing => "Подготовка",
        Key::AudioStateCommit => "Ожидание подтверждения",
        Key::AudioStatePath => "Проверка сетевого пути",
        Key::AudioStateRunning => "Работает",
        Key::AudioStateRebuffering => "Повторная буферизация",
        Key::AudioStateDevicePaused => "Устройство приостановлено",
        Key::AudioStateStopping => "Остановка",
        Key::AudioStateFailed => "Ошибка",
        Key::AudioUnknown => "Неизвестно / недоступно",
        Key::TrayAudioPlayer => "Аудиоплеер",
        Key::TrayAudioSettings => "Настройки аудио",
        Key::TrayAudioStopAll => "Остановить всё аудио",
        Key::TrayAudioMuteReceive => "Выключить принимаемый звук",
        Key::TrayAudioMuteMicrophone => "Выключить микрофон",
        Key::TrayAudioReleasePtt => "Сбросить все PTT микрофона",
        Key::TrayAudioUnavailable => "Аудио недоступно",
        Key::TrayAudioSharing => "Передача системного звука на",
        Key::TrayAudioReceiving => "Приём системного звука от",
        Key::TrayAudioMicrophoneControl => "Управление микрофоном активно",
        Key::TrayAudioCaptureActive => "Захват микрофона активен",
        Key::TrayAudioFault => "Ошибка аудио",
        Key::TrayAudioIdle => "Аудио неактивно",
        Key::AudioConsentRequired => "Оба компьютера должны явно разрешить эту операцию с аудио.",
        Key::AudioRoleConflict => "Роли аудио несовместимы. Проверьте настройки источника и приёмника.",
        Key::AudioUnsupportedBackend => "Этот аудиобэкенд не поддерживает запрошенную операцию.",
        Key::AudioNoUdpPath => "Нет пути UDP для аудио. Проверьте сеть и брандмауэр.",
        Key::AudioPathNone => "Наблюдений UDP-канала с {peer} нет.",
        Key::AudioPathNoPackets => "Нет аутентифицированных UDP-пакетов от {peer}.",
        Key::AudioPathPeerProbes => "Нет проверочных UDP-пакетов от {peer}.",
        Key::AudioPathResponses => "Нет ответов на проверочные UDP-пакеты от {peer}.",
        Key::AudioPathAuthentication => "UDP-пакеты для канала с {peer} не прошли аутентификацию.",
        Key::AudioPathPorts => "{peer} · Локальный UDP {local} · UDP партнёра {remote}",
        Key::AudioPathFirewall => "Если этот канал блокирует брандмауэр, разрешите UDP {port} на приёмнике {listener} только от {source}. Bifrost не меняет правила брандмауэра.",
        Key::AudioPathUnavailable => "Нет аудиоканала",
        Key::AudioDeviceUnavailable => "Аудиоустройство недоступно. Выберите доступное устройство.",
        Key::AudioVirtualMicMissing => "Поддерживаемый виртуальный микрофон недоступен.",
        Key::AudioConfigWrite => "Не удалось сохранить настройку аудио. Активация не подтверждена.",
        Key::AudioRevisionConflict => "Настройки аудио изменены в другом месте. Обновите состояние перед повторным применением.",
        Key::AudioStaleMedia => "Медиасеанс изменился. Обновите состояние перед управлением воспроизведением.",
        Key::AudioUnsupportedCommand => "Эта команда воспроизведения не поддерживается.",
        Key::AudioInvalidConfig => "Настройка аудио недопустима. Проверьте ID, роли и разрешения.",
        Key::AudioCapabilityCapture => "Захват системного звука",
        Key::AudioCapabilityRender => "Вывод аудио",
        Key::AudioCapabilityMute => "Отключение устройства микрофона",
        Key::AudioCapabilityPtt => "Глобальная PTT",
        Key::AudioCapabilityMedia => "Медиасеансы",
        Key::AudioAvailable => "Доступно",
        Key::AudioUnsupported => "Не поддерживается",
        Key::AudioReasonFeature => "Функция аудио не включена в сборку",
        Key::AudioReasonPlatform => "Не поддерживается на этой платформе",
        Key::AudioReasonOs => "Версия ОС слишком старая",
        Key::AudioReasonExclusion => "Безопасное исключение процесса недоступно",
        Key::AudioReasonRelease => "Наблюдение отпускания PTT недоступно",
        Key::AudioReasonServer => "Аудиослужба недоступна",
        Key::AudioReasonPermission => "Доступ запрещён",
        Key::AudioReasonDevice => "Устройство отключено",
        Key::AudioReasonSelection => "Устройство не выбрано",
        Key::AudioReasonWorker => "Аудиопроцесс недоступен",
        Key::AudioHealthCounters => "Получено / потеряно / опоздало / скрыто / опустошения / разрывы / ограничено",
        Key::AudioAdvanced => "Дополнительно",
        Key::AudioDetails => "Подробности",
        Key::AudioUseThisListener => "Слушать на этом компьютере",
        Key::AudioMixAllHint => "Все разрешённые источники звучат одновременно.",
        Key::AudioFollowFocusHint => "Компьютер в фокусе — основной источник, остальные звучат в фоне.",
        Key::AudioEthernetHint => "Проводной профиль рассчитан на низкую задержку в стабильной сети.",
        Key::AudioWifiHint => "Беспроводной профиль устойчивее к колебаниям сети, но может увеличить задержку.",
        Key::AudioListenerFrom => "Приёмник для",
        Key::AudioMicControlInactive => "Управление микрофоном неактивно",
        Key::AudioMilliseconds => "мс",
        Key::Pairs => "Пары",
        Key::Keys => "Клавиши",
        Key::Clipboard => "Буфер обмена",
        Key::Diagnostics => "Диагностика",
        Key::Settings => "Настройки",
        Key::Autostart => "Запускать при входе",
        Key::LanDiscovery => "Поиск в локальной сети",
        Key::PairingRequests => "Принимать запросы на сопряжение",
        Key::PairingRequestWants => "{} хочет подключиться",
        Key::PairingRequestWaiting => "Ожидание ответа {}…",
        Key::PairingRequestAccept => "Принять",
        Key::PairingRequestDecline => "Отклонить",
        Key::PairingRequestDeclined => "Запрос на сопряжение отклонён.",
        Key::PairingRequestTimeout => "Ответ не получен. Попробуйте позже.",
        Key::PairingRequestBusy => "Другой компьютер занят сопряжением. Попробуйте позже.",
        Key::PairingRequestDisabled => "Другой компьютер не принимает запросы на сопряжение.",
        Key::PairingRequestFailed => "Не удалось отправить запрос на сопряжение.",
        Key::PairingRequestLegacy => "Откройте окно сопряжения на {}.",
        Key::PairingRequestIncoming => "Запрос на сопряжение",
        Key::PairingRejected => "Сопряжение отклонено.",
        Key::PairingFailed => "Не удалось завершить сопряжение.",
        Key::PairingSavedLinkFailed => "Сопряжение сохранено, но соединение не запустилось. Попробуйте подключиться снова.",
        Key::PendingLayoutUnresolved => "Отложенная правка схемы требует ручного разрешения; файл сохранён",
        Key::PendingLayoutWriteFailed => "Не удалось завершить отложенную правку схемы; попробуйте снова.",
        Key::LayoutWriteFailed => "Не удалось сохранить схему; попробуйте снова.",
        Key::GameMode => "Игровой режим",
        Key::GameGuardAuto => "Авто",
        Key::GameGuardApps => "Приложения",
        Key::GameGuardAlways => "Всегда",
        Key::GameGuardOff => "Выкл.",
        Key::GameGuardBlockApps => "Блокировать для приложений (через запятую)",
        Key::GameGuardAllowApps => "Разрешать для приложений (через запятую)",
        Key::GameGuardAddCurrent => "Добавить текущее приложение",
        Key::GameGuardSave => "Сохранить игровой режим",
        Key::GameGuardWayland => "Автоопределение недоступно на Wayland",
        Key::GameGuardHelp => "Отключает только переход по краю. Явное переключение и аварийная комбинация работают всегда. Ctrl+Alt+Shift+G: авто / всегда.",
        Key::NearbyComputers => "Компьютеры в локальной сети",
        Key::NoNearbyComputers => "Новых компьютеров не найдено. Можно подключиться по адресу вручную.",
        Key::DiscoveryDisabled => "Поиск выключен в настройках. Подключение по адресу доступно.",
        Key::DiscoveryExplanation => "Находить компьютеры в локальной сети. Для сопряжения по-прежнему нужно сверить код на обоих экранах.",
        Key::PairingWindowOpen => "Окно сопряжения открыто",
        Key::PairingWindowClosed => "Откройте окно сопряжения",
        Key::UnknownSystem => "ОС не указана",
        Key::PhantomNotPaired => "Не сопряжён",
        Key::PhantomDisplaysUnknown => "Дисплеи пока неизвестны",
        Key::HideDiscovered => "Скрыть",
        Key::HiddenDiscovered => "Скрытые",
        Key::ShowDiscovered => "Показать снова",
        Key::WhoThisComputerTrusts => "кому доверяет этот компьютер",
        Key::TheInputServiceSHotkeys => "горячие клавиши службы ввода",
        Key::CopyHerePasteThere => "скопировать здесь — вставить там",
        Key::AReportForTroubleshooting => "отчёт для разбора проблем",
        Key::AddressAndService => "адрес и служба",
        Key::ThemeAndBackground => "тема и фон",
        Key::AppearanceLinks => "Связи",
        Key::AppearanceClouds => "Облака",
        Key::AppearanceCursor => "Курсор",
        Key::Left => "Слева",
        Key::Right => "Справа",
        Key::Top => "Сверху",
        Key::Bottom => "Снизу",
        Key::State => "состояние",
        Key::Layout => "раскладка",
        Key::TakeControl => "взять управление",
        Key::GiveControlBack => "отдать управление",
        Key::OpenThePairingWindow => "открыть окно сопряжения",
        Key::ConnectByAddress => "подключиться по адресу",
        Key::AnswerThePairing => "ответ на сопряжение",
        Key::SaveTheLayout => "сохранить раскладку",
        Key::TheClipboard => "буфер обмена",
        Key::TheEdgeEffects => "эффекты краёв",
        Key::RemoveAComputerFromThePair => "удалить компьютер из пары",
        Key::SaveTheDiagnostics => "сохранить диагностику",
        Key::ForgetThePortalGrants => "забыть разрешения порталов",
        Key::StartTheInputServiceAgain => "повторить запуск службы ввода",
        Key::StopTheService => "остановить службу",
        Key::Done => "Готово: {}",
        Key::Failed => "Не получилось: {}",
        Key::TheSettingsWereNotReadTheDefaultsAreShown => "Настройки не прочитаны ({}), показаны стандартные значения",
        Key::ComputerNamed => "компьютер {}",
        Key::TheServiceHasNotAnsweredYet => "служба ещё не отвечала",
        Key::TheServiceIsStopped => "Служба остановлена",
        Key::TheServiceIsStopping => "Служба останавливается",
        Key::Request => "запрос",
        Key::CouldNotStartTheService => "Не удалось запустить службу: {}",
        Key::CouldNotStartTheService2 => "не удалось запустить службу ({})",
        Key::TheServiceDidNotAnswerInSeconds => "Служба не ответила за {seconds} с",
        Key::PairingOffersACodeToCompare => "Сопряжение: партнёр {} предлагает сверить код",
        Key::PairingCancelled => "Сопряжение отменено: начата новая попытка. Старый код больше не действует.",
        Key::WithoutAName => "без имени",
        Key::TheServiceSentAnUnexpectedFrame => "Служба прислала неожиданный кадр ({})",
        Key::LayoutRevisionFrom => "Раскладка: ревизия {} от {}",
        Key::LayoutRevisionIsOlderThanTheCurrentThePreviousOneWasKept => "Раскладка: ревизия {} старше текущей {} — оставлена прежняя",
        Key::LayoutReceivedRevisionFromMembers => "Раскладка получена: ревизия {} от {}, участников {}",
        Key::ThePairingWindowIsOpenS => "Окно сопряжения открыто: {} ({} с)",
        Key::ThePairingWindowIsClosed => "Окно сопряжения закрыто",
        Key::ComputerTitle => "Компьютер",
        Key::AnAnswerToAnUnknownRequest => "Ответ на неизвестный запрос ({})",
        Key::NameIsPaired => "{name} сопряжён",
        Key::TheServiceIsNotAnswering => "Служба не отвечает",
        Key::TheServiceIsRunning => "Служба работает",
        Key::TheServiceIsNotRunning => "Служба не запущена",
        Key::NoDataFromTheService => "Нет данных от службы",
        Key::InputHere => "Ввод здесь",
        Key::PreparingTheSwitch => "Готовим переход…",
        Key::TheOtherComputer => "другой компьютер",
        Key::InputOnPeer => "Управляете: {peer}",
        Key::ReceivingInput => "Принимаете ввод от {peer}",
        Key::ControlledElsewhere => "Управление у {peer}",
        Key::ReturningInput => "Возвращаем управление…",
        Key::ClaimInput => "Забрать управление",
        Key::ReturnInput => "Вернуть управление сюда",
        Key::DisableClipboard => "Отключить общий буфер",
        Key::FastConnection => "Быстрая связь",
        Key::NormalConnection => "Связь в норме",
        Key::SlowConnection => "Заметная задержка связи",
        Key::UnevenConnection => "Задержка связи меняется",
        Key::InputStoppedBecauseOfAnError => "Ввод остановлен из-за ошибки",
        Key::InputTheServiceReportedAnUnknownStateOther => "Ввод: служба сообщила неизвестное состояние ({other})",
        Key::Layout2 => "раскладка {}",
        Key::Connected => "Есть связь",
        Key::Disconnected => "Нет связи",
        Key::LinkIsInactiveTheDisplayWasNotFound => "Связь {} неактивна: экран не найден",
        Key::LinkIsInactiveDisplayWasNotFound => "Связь {} неактивна: экран «{}» не найден",
        Key::TheDisplaysHaveNotArrivedYet => "экраны не определены",
        Key::NobodyYetOpenThePairingWindow => "Пока никого: откройте окно сопряжения",
        Key::Online => "в сети",
        Key::Offline => "не в сети",
        Key::OwnsTheKeyboard => "управляет клавиатурой",
        Key::DoesNotOwnTheKeyboard => "не управляет клавиатурой",
        Key::Unknown => "неизвестно",
        Key::NoDataFromTheService2 => "нет данных от службы",
        Key::TheOwnerSSession => "сеанс владельца {}",
        Key::ThisComputerTitle => "Этот компьютер",
        Key::NoOwner => "нет владельца",
        Key::TheInputServiceIsStopped => "Служба ввода остановлена",
        Key::WaylandInputDisconnected => "Wayland завершил сеанс ввода. Чтобы снова принимать управление, повторите подключение.",
        Key::NoEmergencyKeyTheKeyboardCanOnlyBeReleasedWithTheMouseHere => "Нет аварийной клавиши: прервать захват клавиатуры на этом компьютере можно только мышью",
        Key::PhysicalInputHereDoesNotEndTheSessionByItselfOnlyTheSourceCanSwitch => "Физический ввод на этом компьютере не завершает сеанс автоматически — переключение только с источника",
        Key::TheSharedClipboardIsUnavailable => "Общий буфер обмена недоступен",
        Key::ThisComputerDoesNotAcceptAnAbsolutePointerPosition => "Этот компьютер не принимает абсолютное положение курсора",
        Key::ThisComputerCannotCaptureInput => "Этот компьютер не может перехватывать ввод",
        Key::ThisComputerCannotInjectEvents => "Этот компьютер не может вводить события",
        Key::LimitationOther => "Ограничение: {other}",
        Key::ThePortalGrantIsBeingRestoredFromTheSavedTokenNoDialogIsExpected => "Разрешение портала восстанавливается из сохранённого токена; диалог не ожидается",
        Key::APortalPermissionDialogIsExpectedConfirmItOrThisNodeCannotTakeInput => "Ожидается диалог разрешения портала — подтвердите его, иначе узел не сможет принять ввод",
        Key::AccessWasDeniedInThePermissionDialogPressForgetThePortalGrantsInTheSettingsAndTryAgain => "Доступ отклонён в диалоге разрешения. Нажмите «Забыть разрешения порталов» в настройках и попробуйте снова",
        Key::DesktopPortalsAreUnavailableOnThisSystem => "Порталы рабочего стола недоступны на этой системе",
        Key::WaylandInputCanOnlyBeCapturedThroughDesktopPortals => "Wayland: перехват ввода возможен только через порталы рабочего стола",
        Key::LastMessage => "Последнее сообщение: {}",
        Key::DelayJitterMs => "Сеть (RTT p95): {} мс, разброс {} мс",
        Key::ApproxLatencyMs => "≈ {} мс",
        Key::SubMillisecondLatency => "<1 мс",
        Key::NoAddressIsSelectedPickOneInTheListAndPressApplyAgain => "адрес не выбран — выберите адрес в списке и нажмите «Применить» снова",
        Key::TheSettingsDirectoriesAreUnknownRestartTheWindowWithoutSpecialFlags => "каталоги настроек не определены — перезапустите окно без особых параметров",
        Key::TheAddressIsSaved => "Адрес сохранён",
        Key::TheAddressWasNotSaved => "адрес не сохранён ({})",
        Key::CouldNotStopTheServiceWhy2 => "не удалось остановить службу ({why})",
        Key::CouldNotStartTalkingToTheServiceError => "не удалось запустить обмен со службой: {error}",
        Key::TheServiceIsAlreadyRunningAndAnswering => "служба уже запущена и отвечает",
        Key::ProgramDidNotStopProcessPidCode => "{program} не остановил процесс {pid} (код {code})",
        Key::Unknown2 => "неизвестен",
        Key::ProgramDidNotStartError => "{program} не запустился: {error}",
        Key::CouldNotWorkOutTheDirectoriesWhy => "не удалось определить каталоги: {why}",
        Key::CouldNotWorkOutTheDirectories => "Не удалось определить каталоги: {}",
        Key::NoCode => "без кода",
        Key::NoEmergencyKey => "нет аварийной клавиши",
        Key::TheSessionCannotBeEndedWithPhysicalInput => "нет завершения сеанса по физическому вводу",
        Key::TheSharedClipboardIsUnavailable2 => "общий буфер обмена недоступен",
        Key::NoAbsolutePointer => "нет абсолютного курсора",
        Key::InputCannotBeCaptured => "нет перехвата ввода",
        Key::EventsCannotBeInjected => "нет ввода событий",
        Key::TheLayoutWasChangedOnAnotherComputer => "раскладку изменили на другом компьютере",
        Key::TheLayoutDocumentIsInvalid => "документ раскладки неверный",
        Key::ThereIsNoCoordinatorOwner => "нет координатора (владельца)",
        Key::TheCoordinatorDidNotConfirmTheEdit => "координатор не подтвердил правку",
        Key::ThatEditIsGone => "такой правки больше нет",
        Key::ThisComputerIsNotPaired => "этот компьютер не в паре",
        Key::CouldNotWriteThePeerList => "не удалось записать список пар",
        Key::TheClipboardDidNotTurnOn => "буфер обмена не включился",
        Key::CouldNotWriteTheDiagnosticsFile => "не удалось записать файл диагностики",
        Key::ThePairingCouldNotBeAgreed => "не удалось договориться о сопряжении",
        Key::ThePairingWindowIsAlreadyClosed => "окно сопряжения уже закрылось",
        Key::ThePairingWindowIsAlreadyOpen => "окно сопряжения уже открыто",
        Key::ThePairingWindowIsNotOpen => "окно сопряжения не открыто",
        Key::TheAddressIsWrong => "адрес неверный",
        Key::ThisPairingIsNoLongerWaitingForAnAnswer => "это сопряжение уже не ждёт ответа",
        Key::TakingControlDidNotWork => "взять управление не получилось",
        Key::TheSwitchDidNotWork => "переключение не получилось",
        Key::ThePortalsDidNotAnswer => "порталы не ответили",
        Key::TheInputAgentIsGone => "агент ввода потерян",
        Key::TheCoreDidNotUnderstandTheRequest => "ядро не поняло запрос",
        Key::CodeOther => "код {other}",
        Key::ControlRequestAccepted => "запрос управления принят",
        Key::ControlWasGivenBack => "управление отдано",
        Key::Connecting => "подключение начато",
        Key::TheAnswerWasSent => "ответ отправлен",
        Key::TheLayoutIsSaved => "раскладка сохранена",
        Key::TheClipboardWasSwitched => "буфер обмена переключён",
        Key::TheEdgeEffectsWereSwitched => "эффекты краёв переключены",
        Key::TheComputerWasRemovedFromThePair => "компьютер удалён из пары",
        Key::ThePortalGrantsWereForgotten => "разрешения порталов забыты",
        Key::TheInputServiceIsStartingAgain => "повторный запуск службы ввода начат",
        Key::TheServiceIsStopping2 => "остановка службы начата",
        Key::TheDiagnosticsAreSaved => "диагностика сохранена",
        Key::ThePairingWindowIsOpen => "окно сопряжения открыто",
        Key::TheCoreAnswered => "ядро ответило",
        Key::TheLayoutWasChangedOnAnotherComputerDragItAgain => "раскладку изменили на другом компьютере — перетащите ещё раз",
        Key::TheCodesDidNotMatchOrThePartnerRefused => "коды не совпали или партнёр отказался",
        Key::PutTheComputerNextToANeighbourWithoutOverlaps => "Поставьте компьютер рядом с соседом, без пересечений",
        Key::Saved => "Сохранено",
        Key::Computer => "компьютер",
        Key::ComputersFew => "компьютера",
        Key::ComputersMany => "компьютеров",
        Key::Display => "экран",
        Key::DisplaysFew => "экрана",
        Key::DisplaysMany => "экранов",
        Key::Input => "ввод",
        Key::ThisComputer => "этот компьютер",
        Key::ThisComputerBackend => "этот компьютер · {backend}",
        Key::InputHere2 => "ввод здесь",
        Key::Offline2 => "офлайн",
        Key::LightTheme => "Светлая тема",
        Key::DarkTheme => "Тёмная тема",
        Key::Appearance => "Оформление",
        Key::OpenThePairingWindow2 => "Открыть окно сопряжения",
        Key::Remove => "Удалить",
        Key::RemoveFromThePairYouWillHaveToPairAgain => "Удалить «{}» из пары? Сопрягать придётся заново.",
        Key::YesRemove => "Да, удалить",
        Key::Cancel => "Отмена",
        Key::Empty => "Пусто",
        Key::NobodyYetOpenThePairingWindow2 => "Пока никого: откройте окно сопряжения.",
        Key::Emergency => "Аварийная",
        Key::TheEmergencyKeyIsUnavailableOnThisSystemTheKeyboardCanOnlyBeReleasedWithTheMouse => "На этой системе аварийная клавиша недоступна: прервать захват клавиатуры можно только мышью.",
        Key::AlwaysGivesTheMouseAndKeyboardBackToThisComputerEvenIfTheServiceIsStuck => "Всегда возвращает мышь и клавиатуру этому компьютеру — даже если служба зависла.",
        Key::SharedClipboard => "Общий буфер",
        Key::On => "Включён",
        Key::Off => "Выключен",
        Key::Applying => "Применяем…",
        Key::ThisSystemCannotCarryTheClipboard => "Эта система не может передавать содержимое буфера обмена",
        Key::TextCanBeCopiedOnOneComputerAndPastedOnTheOther => "Текст можно копировать на одном компьютере и вставлять на другом",
        Key::TheSharedClipboardIsOff => "Общий буфер обмена выключен",
        Key::PortalClipboardText => "Отправка текста",
        Key::PortalClipboardRestricted => "Приём работает. Без метки безопасности текст отсюда не отправляется.",
        Key::AllowPortalText => "Разрешить",
        Key::BlockPortalText => "Блокировать",
        Key::PortalClipboardRisk => "Отправлять текст без метки безопасности? Пароли без метки могут попасть на другие компьютеры и в историю. Помеченные секреты всегда блокируются.",
        Key::TheServiceReportedThatTheSharedClipboardIsUnavailable => "Служба сообщила: общий буфер обмена недоступен",
        Key::WhatIsCarried => "Что передаётся",
        Key::TextOnlyNoFilesNoImages => "Только текст. Файлы и изображения — нет.",
        Key::TextAndImagesNoFiles => "Текст и изображения. Файлы — нет.",
        Key::Images => "Изображения",
        Key::ThisSystemCannotSendImages => "Эта система не может передавать изображения",
        Key::ImagesAreSentAsPngUpToTheConfiguredSizeAndAreNotKeptInHistory => "Изображения передаются как PNG в пределах заданного размера и не сохраняются в истории",
        Key::TheClipboardNeverReachesTheDiagnosticsReports => "Содержимое буфера не попадает в отчёты диагностики",
        Key::Report => "Отчёт",
        Key::SaveTheDiagnostics2 => "Сохранить диагностику",
        Key::NoReportHasBeenSavedYet => "Отчёт ещё не сохранялся",
        Key::TheServiceWritesTheReportWithoutKeysAndWithoutTheClipboard => "Служба запишет отчёт без ключей и содержимого буфера обмена",
        Key::Directory => "Каталог",
        Key::TheServiceSStateDirectoryIsUnknown => "каталог состояния службы не определён",
        Key::StartAgain => "Повторить запуск",
        Key::State2 => "Состояние",
        Key::Link => "Связь: {}",
        Key::LANAddress => "Адрес в LAN",
        Key::AutomaticLan => "Авто (без VPN)",
        Key::AutomaticLanHint => "Служба перезапустится и сможет сама выбирать другую локальную сеть.",
        Key::Apply => "Применить",
        Key::AfterApplyTheServiceRestartsOnTheNewAddress => "После «Применить» служба перезапустится с новым адресом",
        Key::Service => "Служба",
        Key::Version => "Версия",
        Key::CheckUpdates => "Проверить обновления",
        Key::StartupUpdates => "Обновления при запуске",
        Key::UpdateAllComputers => "Обновить все компьютеры",
        Key::AllowRemoteUpdates => "Разрешать обновления с других компьютеров",
        Key::VersionUnknown => "Версия неизвестна",
        Key::UpdatePending => "Ожидает обновления",
        Key::UpdateRestarting => "Перезапуск…",
        Key::UpdateCoreTimeout => "Служба не подключилась за 30 секунд после обновления. Окно останется открытым.",
        Key::UpdateDone => "Обновлено",
        Key::UpdateRefused => "Обновление отклонено",
        Key::UpdateUnreachable => "Компьютер недоступен",
        Key::UpdatePeersFirst => "Сначала обновятся другие компьютеры, затем этот. Bifrost перезапустится; ввод вернётся сюда.",
        Key::RemoteUpdateNotice => "Запрос обновления с другого компьютера: {}",
        Key::RemoteUpdateFromVersion => "{} запросил обновление до версии {}",
        Key::RemoteUnpairNotice => "{} удалил сопряжение с этим компьютером",
        Key::PairingMaybeRemoved => "возможно, сопряжение удалено на том компьютере",
        Key::CheckingUpdates => "Проверяем обновления…",
        Key::UpToDate => "У вас последняя версия",
        Key::UpdateAvailable => "Доступна версия {}",
        Key::InstallUpdate => "Обновить",
        Key::UpdateLater => "Позже",
        Key::SkipUpdate => "Пропустить эту версию",
        Key::UpdateDetails => "Подробнее",
        Key::UpdateConfirm => "Bifrost перезапустится, ввод вернётся на этот компьютер",
        Key::DownloadingUpdate => "Загрузка обновления…",
        Key::UpdateNoPermission => "Нет прав на запись в {}: обновите вручную",
        Key::UpdateError => "Не удалось проверить или установить обновление",
        Key::UpdatePackageManaged => "Установкой управляет пакетный менеджер ({}): обновите пакетом",
        Key::UpdateStopFailed => "Служба или трей не завершились и не освободили IPC за 10 секунд; перезапустите Bifrost вручную",
        Key::Restart => "Перезапустить",
        Key::Stop => "Остановить",
        Key::TheSettingsWereCreatedAutomaticallyConfigToml2 => "Настройки созданы автоматически (config.toml).",
        Key::Understood => "Понятно",
        Key::Portals => "Порталы",
        Key::ForgetThePortalGrants2 => "Забыть разрешения порталов",
        Key::TheServiceWillAskForTheGrantsAgain => "Служба попросит разрешения заново",
        Key::KeyboardShortcut => "сочетание клавиш",
        Key::KeyboardShortcutSaved => "сочетание клавиш сохранено",
        Key::History => "История",
        Key::Refresh => "Обновить",
        Key::ClearHistory => "Очистить историю",
        Key::Copy => "Копировать",
        Key::Sent => "Отправлено отсюда",
        Key::Received => "Получено",
        Key::Copied => "Скопировано здесь",
        Key::ClipboardHistoryPrivacy => "До 30 текстов в памяти. Помеченные секреты не сохраняются.",
        Key::TheHistoryIsEmptyForNow => "История пока пуста",
        Key::Transfer => "Передача",
        Key::HistoryEntryMetadata => "{direction} · {peer_name} · {age} · {size}",
        Key::SendClipboardTo => "Отправить на…",
        Key::ClipboardSentTo => "Текст отправлен на {target}",
        Key::ClipboardSendFailed => "Не удалось отправить на {target}: {detail}",
        Key::ClipboardRouting => "Буфер обмена",
        Key::ClipboardFollow => "За курсором",
        Key::ClipboardBroadcast => "Всем сразу",
        Key::ClipboardFollowHint => "Скопированный здесь текст следует за курсором после остановки. Из истории можно отправить его на выбранный компьютер.",
        Key::ClipboardBroadcastHint => "Скопированный здесь текст отправляется всем подключённым доверенным компьютерам.",
        Key::ConfirmClearHistory => "Очистить историю на этом компьютере?",
        Key::JustNow => "только что",
        Key::AMinuteAgo => "минуту назад",
        Key::MinutesAgoOne => "{n} минуту назад",
        Key::MinutesAgoFew => "{n} минуты назад",
        Key::MinutesAgoMany => "{n} минут назад",
        Key::AnHourAgo => "час назад",
        Key::HoursAgoOne => "{n} час назад",
        Key::HoursAgoFew => "{n} часа назад",
        Key::HoursAgoMany => "{n} часов назад",
        Key::Yesterday => "вчера",
        Key::DaysAgoOne => "{n} день назад",
        Key::DaysAgoFew => "{n} дня назад",
        Key::DaysAgoMany => "{n} дней назад",
        Key::BytesAbbreviation => "Б",
        Key::KibibytesAbbreviation => "КиБ",
        Key::MebibytesAbbreviation => "МиБ",
        Key::TheClipboardHistory => "история буфера обмена",
        Key::CopyFromTheHistory => "скопировать из истории",
        Key::ClearTheClipboardHistory => "очистить историю буфера",
        Key::TheClipboardHistoryIsRefreshed => "история буфера обновлена",
        Key::TheTextIsCopied => "текст без форматирования в местном буфере. Вставьте его в нужном приложении.",
        Key::TheClipboardHistoryIsCleared => "история буфера очищена",
        Key::OpenBifrost => "Открыть Bifrost",
        Key::SendInputTo => "Передать ввод → {}",
        Key::StopTheService2 => "Остановить службу",
        Key::QuitTheServiceKeepsRunning => "Закрыть трей (служба продолжит работать)",
        Key::Language => "Язык",
        Key::Pairing => "Сопряжение",
        Key::NextComputer => "Следующий компьютер",
        Key::ReturnHere => "Вернуться сюда",
        Key::SourceLocalSoundReleaseHint => "«Вернуться сюда» и аварийная комбинация снимают автоматическую тишину выхода Source, не останавливая передачу. Действует и при местном вводе, до выключения и нового включения передачи. Заранее заглушённый выход остаётся заглушённым; микрофон не меняется.",
        Key::ClaimOwnership => "Забрать управление",
        Key::Change => "Изменить",
        Key::Reset => "По умолчанию",
        Key::PressAShortcutEscCancels => "Нажмите сочетание. Esc — отмена.",
        Key::Unavailable => "Недоступно",
        Key::WaitingForTheServiceStatus => "Ожидаем состояние службы",
        Key::InvalidShortcut => "Недопустимое сочетание",
        Key::NoAddressIsSelected => "адрес не выбран",
        Key::PickAnAddressOnTheLocalNetworkInTheSettings => "Выберите адрес в локальной сети в настройках.",
        Key::ThisAddressIsTypedOnTheOtherComputerChangeItInTheSettings => "Этот адрес вводят на другом компьютере. Сменить — в настройках.",
        Key::PairingWindow => "Окно сопряжения",
        Key::LeftS => "] {left} с",
        Key::TellThisAddressToTheOtherComputerSOwnerTheWindowClosesByItself => "Скажите этот адрес владельцу другого компьютера. Окно закроется само.",
        Key::ClosePairingWindow => "Закрыть окно сопряжения",
        Key::OpenTheWindowOnOneComputerAndTypeTheAddressOnTheOther => "На одном компьютере откройте окно, на другом введите адрес.",
        Key::TheWindowClosesByItselfIn120Seconds => "Окно закроется само через 120 секунд",
        Key::ConnectByAddress2 => "Подключиться по адресу",
        Key::TheAddressFromTheOtherComputerSScreen => "Адрес с экрана другого компьютера",
        Key::Connect => "Подключиться",
        Key::Connecting2 => "Подключаемся…",
        Key::TheOtherComputerSPairingWindowShowsTheAddress => "Адрес показывает окно сопряжения на другом компьютере",
        Key::PairingCode => "Код сопряжения",
        Key::LegacyPairingWarning => "LEGACY: слабая защита кода сопряжения. Перед подтверждением проверьте компьютер независимым способом.",
        Key::IsConnectingDoTheCodesMatch => " подключается — коды совпадают?",
        Key::YesTheyMatch => "Да, совпадают",
        Key::No => "Нет",
        Key::Collapse => "Свернуть",
        Key::Details => "Подробнее",
        Key::THISSHA256 => "ЭТОТ · SHA-256 {}",
        Key::TheFingerprintsMatchButTheCodesDoNotDoNotAgree => "Отпечатки совпадают, а коды нет — не соглашайтесь.",
        Key::ThePairIsMade => "Пара создана",
        Key::NameIsPairedTheTrustIsSavedNoNeedToRepeatThis => "{name} сопряжён. Доверие сохранено — повторять не нужно.",
        Key::Done3 => "Готово",
        Key::ConnectingToTheOtherComputer => "Подключаемся к другому компьютеру…",
        Key::WaitingForTheOtherComputerToConnect => "Ждём, пока другой компьютер подключится…",
        Key::TheCodeAppearsAfterTheConnection => "Код появится после подключения",
        Key::SixDigitsAppearOnBothScreensAtOnce => "Шесть цифр появятся на обоих экранах одновременно",
        Key::Appearance2 => "Внешний вид",
        Key::Theme => "Тема",
        Key::Light => "Светлая",
        Key::Dark => "Тёмная",
        Key::ASCIIIsoline => "ASCII-мост",
        Key::Line => "Линия",
        Key::BackgroundParticles => "Фон · частицы",
        Key::Gather => "Собираются",
        Key::Scatter => "Разлетаются",
        Key::Still => "Без движения",
        Key::ParticleSpeed => "Скорость частиц",
        Key::ASCIIClouds => "ASCII-облака",
        Key::NoClouds => "Без облаков",
        Key::EdgeEffects => "Эффекты у краёв",
        Key::HideTheCursorWhileInputIsOnAnotherComputer => "Прятать курсор, пока ввод на другой машине",
        Key::TheLayoutHasNotArrivedYet => "Раскладка ещё не получена",
        Key::AddComputer => "Добавить компьютер",
        Key::ContinuePairing => "Продолжить сопряжение",
        Key::ClosePanel => "Закрыть панель",
        Key::ArrangeMonitors => "Перетащите экраны как на столе. Выберите экран или мост для настройки.",
        Key::FitMonitors => "Показать все экраны",
        Key::Start => "Запустить",
        Key::OnceMore => "Ещё раз",
        Key::EnableBridge => "Включить мост",
        Key::DisableBridge => "Отключить мост",
        Key::BridgeDisabled => "Мост отключён вручную",
        Key::BridgeShortCandidate => "Короткое перекрытие — включите вручную",
        Key::BridgeAllSegments => "Изменение относится ко всем полосам этого моста",
        Key::BridgeProperties => "Свойства моста",
        Key::EdgeBehavior => "Переход с этого компьютера",
        Key::ArmEdge => "Разрешить переход",
        Key::EdgeFree => "Свободный",
        Key::EdgeFreeHint => "Переходите сразу, как только указатель достигнет края.",
        Key::EdgeSmart => "Умный",
        Key::EdgeSmartHint => "Ведите указатель поперёк края. Движение вдоль края не переключает экран.",
        Key::EdgeResistance => "С сопротивлением",
        Key::EdgeResistanceHint => "Дойдите до края и продолжите движение в ту же сторону.",
        Key::EdgeDwell => "С задержкой",
        Key::EdgeDwellHint => "Остановите указатель у края. Чтобы отменить переход, отведите его назад.",
        Key::EdgeShortcut => "Только с клавишей",
        Key::EdgeShortcutHint => "У края нажмите и отпустите сочетание. Переход возможен, когда все клавиши и кнопки отпущены.",
        Key::EdgeBlocked => "Заблокирован",
        Key::EdgeBlockedHint => "Используйте трей или сочетание для переключения. Возврат на исходный экран доступен.",
        Key::EdgeNeedsKey => "Назначьте «Разрешить переход» в разделе «Клавиши».",
        Key::EdgeMilliseconds => " мс",
        Key::EdgeCorners => "Защитить углы",
        Key::EdgeControls => "Защитить кнопки окна",
        Key::EdgeTaskbar => "Где панель задач?",
        Key::EdgeNoStrip => "Не учитывать",
        Key::EdgeTaskbarHint => "Указатель не переходит через полосу вдоль выбранного края.",
        Key::EdgePortal => "Портал не сообщает об удержании у края. Используйте свободный переход, если система разрешает передавать ввод.",
        Key::EdgeLighter => "Легче",
        Key::EdgeFirmer => "Туже",
        Key::EdgeInvalid => "Не удалось применить правило. Выберите режим ещё раз.",
        Key::EdgeLimit => "Достигнут предел в 128 правил. Верните ненужным переходам исходные настройки.",
        Key::EdgeStale => "Схема изменилась. Выберите мост заново и проверьте правило.",
        Key::EdgeSaved => "Правило перехода для этих экранов сохранено.",
        Key::BridgeEndpoints => "{} · дисплей {} ↔ {} · дисплей {}",
        Key::BridgeLengths => "Длины краёв, логические пиксели: {} / {}",
        Key::DiagonalInches => "Диагональ, дюймы",
        Key::SizeSource => "Источник размера",
        Key::SizeSourceAuto => "Авто",
        Key::SizeSourceManual => "Вручную",
        Key::SizeSourceUnknown => "Неизвестно",
        Key::ResetDisplaySize => "Сбросить размер",
        Key::DisplaySizeMapOnly => "Размер для карты и калибровки мыши. Разрешение и масштаб ОС не меняются.",
        Key::InvalidDiagonal => "Введите диагональ от 3 до 120 дюймов",
        Key::ResizeDisplay => "Изменить размер дисплея",
        Key::ApplyDisplaySize => "Применить размер",
        Key::ShiftDragDisplay => "Shift + перетаскивание — переместить только этот дисплей",
        Key::DoctorTitle => "Диагностика Bifrost",
        Key::DoctorSummary => "Проверок: {} · ОК {} · ВНИМ {} · ОШИБ {} · ПРОП {} · НЕИЗВ {}",
        Key::DoctorGroupBuild => "Сборка",
        Key::DoctorGroupSession => "Сеанс и бэкенд",
        Key::DoctorGroupPaths => "Файлы и каталоги",
        Key::DoctorGroupCore => "Ядро и порты",
        Key::DoctorGroupSystem => "Система",
        Key::DoctorStatusPass => "ОК",
        Key::DoctorStatusWarn => "ВНИМ",
        Key::DoctorStatusFail => "ОШИБ",
        Key::DoctorStatusSkipped => "ПРОП",
        Key::DoctorStatusUnknown => "НЕИЗВ",
        Key::DoctorBuildVersion => "Версия и протокол",
        Key::DoctorBuildVersionDetail => "Bifrost {}, протокол {}.{}, N_max = {}, кадр ввода {} Б, кадр буфера {} Б, кадр IPC {} Б, кадр сопряжения {} Б",
        Key::DoctorReleaseKey => "Ключ подписи релизов",
        Key::DoctorReleaseKeyOk => "Ed25519, SPKI {} байт; обновления проверяются этим ключом до загрузки",
        Key::DoctorReleaseKeyBad => "встроенный ключ подписи релизов непригоден: {}",
        Key::DoctorSessionBackend => "Сеанс и выбранный бэкенд",
        Key::DoctorSessionBackendOk => "сеанс {}, бэкенд {}",
        Key::DoctorSessionBackendUnsupported => "сеанс не поддерживается: {}",
        Key::DoctorSessionX11 => "Расширения X11",
        Key::DoctorSessionX11Ok => "XTEST, XInput2 и RANDR на месте",
        Key::DoctorSessionX11Missing => "не хватает расширений: {}",
        Key::DoctorSessionX11Skipped => "X-сервер недоступен: расширения не проверялись",
        Key::DoctorSessionPortals => "Порталы рабочего стола",
        Key::DoctorSessionPortalsDetail => "InputCapture {}, RemoteDesktop {}, Clipboard {}, GlobalShortcuts {}; реализация: {}",
        Key::DoctorSessionPortalsSkipped => "шина сеанса недоступна: версии порталов не прочитаны",
        Key::DoctorSessionCapabilities => "Возможности сеанса",
        Key::DoctorSessionCapabilitiesDetail => "по предварительной проверке: {}; недоступно: {}",
        Key::DoctorWaylandCapabilities => "Возможности сеанса: {}; недоступно: {}. Приём требует разрешения портала. Передача ввода отключена: состояние физических клавиш неизвестно.",
        Key::DoctorDirPresentOwnerOnly => "{}: доступен только владельцу, запись есть",
        Key::DoctorDirMissing => "{}: отсутствует; первый запуск `bifrost run` создаёт его",
        Key::DoctorDirNotADirectory => "{}: существует, но это не каталог",
        Key::DoctorDirNotWritable => "{}: владелец не может писать (режим {})",
        Key::DoctorDirWiderThanOwner => "{}: доступен другим пользователям (режим {})",
        Key::DoctorUnreadable => "{}: не удалось прочитать: {}",
        Key::DoctorIdentityKey => "Приватный ключ узла",
        Key::DoctorIdentityKeyOk => "файл есть, доступен только владельцу, {} байт",
        Key::DoctorIdentityKeyMissing => "файла нет: узел ещё не создавал личность",
        Key::DoctorIdentityKeyInsecure => "файл доступен не только владельцу: ядро откажется стартовать",
        Key::DoctorTrustStore => "Хранилище доверия",
        Key::DoctorTrustStoreOk => "записей {}: активных {}, отозванных {}",
        Key::DoctorTrustStoreMissing => "файла нет: ни один компьютер не сопряжён",
        Key::DoctorTrustStoreRecovered => "основной файл не прочитался, загружена резервная копия; записей {}: активных {}, отозванных {}",
        Key::DoctorTrustStoreCorrupt => "файл и резервная копия не читаются: {}",
        Key::DoctorConfig => "Файл конфигурации",
        Key::DoctorConfigOk => "config_version {}, документ валиден; резервная копия: {}",
        Key::DoctorConfigMissing => "файла нет: первый запуск `bifrost run` создаёт его",
        Key::DoctorConfigInvalid => "документ не прошёл проверку: {}",
        Key::DoctorConfigErrorParse => "не TOML, неизвестный ключ или неверный тип",
        Key::DoctorConfigErrorIo => "ошибка ввода-вывода: {}",
        Key::DoctorConfigErrorMissingVersion => "config_version отсутствует",
        Key::DoctorConfigErrorUnsupportedVersion => "config_version {} не поддерживается",
        Key::DoctorConfigErrorInvalid => "{}: ожидается {}",
        Key::DoctorConfigErrorLocked => "файл держит другой писатель",
        Key::DoctorConfigErrorOther => "документ не читается",
        Key::DoctorCoreRunning => "Запущенное ядро",
        Key::DoctorCoreRunningYes => "ядро отвечает по локальному каналу управления",
        Key::DoctorCoreRunningNo => "ядро не запущено",
        Key::DoctorCoreRunningUnknown => "не удалось опросить канал управления: {}",
        Key::DoctorCoreNoRuntimeDirectory => "нет пригодного runtime-каталога, спрашивать некого",
        Key::DoctorCoreNoEndpoint => "не удалось построить локальный канал управления",
        Key::DoctorCoreNoRuntime => "не удалось запустить локальный runtime",
        Key::DoctorCoreUnexpectedReply => "канал управления ответил не на тот запрос",
        Key::DoctorCoreTimeout => "канал управления не ответил вовремя",
        Key::DoctorPorts => "Порты из конфигурации",
        Key::DoctorPortsOk => "ввод {} / буфер {}; документированные значения — {} / {}",
        Key::DoctorPortsCollide => "порт ввода и порт буфера совпадают: {}; второй слушатель не поднимется",
        Key::DoctorInputListener => "Слушатель ввода",
        Key::DoctorInputListenerOk => "порт ввода {} свободен",
        Key::DoctorInputListenerBusy => "порт {} занять нельзя: {}",
        Key::DoctorClipboardListener => "Слушатель общего буфера",
        Key::DoctorClipboardListenerOk => "порт буфера {} свободен",
        Key::DoctorClipboardListenerBusy => "порт {} занять нельзя: {}",
        Key::DoctorDiscovery => "UDP-порт обнаружения",
        Key::DoctorDiscoveryOk => "UDP {} свободен",
        Key::DoctorDiscoveryBusy => "UDP {} занять нельзя: {}",
        Key::DoctorClock => "Часы",
        Key::DoctorClockOk => "монотонные часы читаются; системное время {}",
        Key::DoctorClockNoMonotonic => "монотонные часы недоступны: дедлайны ввода не могут быть выданы",
        Key::DoctorClockWallBeforeRelease => "системное время {} раньше даты первого релиза: записи с отметками времени будут неверными",
        Key::DoctorAudio => "Аудио (только конфигурация)",
        Key::DoctorAudioDetail => "включено: {}, роль: {}, медиа-порт: {}; устройства и возможности doctor не опрашивает",
        Key::DoctorNotApplicable => "неприменимо на этой ОС",
        Key::DoctorNotARegularFile => "не обычный файл",
        Key::DoctorRuntimeMissing => "нет пригодного runtime-каталога: цепочка XDG_RUNTIME_DIR → /run/user/<uid> → /tmp/bifrost-<uid> не дала результата",
        Key::DoctorPortalRestore => "Портальные токены",
        Key::DoctorPortalRestoreOk => "файл есть, доступен только владельцу, {} байт; содержимое не читается",
        Key::DoctorPortalRestoreMissing => "файла нет: портальные разрешения ещё не выдавались",
        Key::DoctorPortalRestoreInsecure => "файл доступен не только владельцу",
        Key::DoctorTray => "Значок в трее",
        Key::DoctorTrayReady => "значок на экране: трей запущен и сообщил готовность",
        Key::DoctorTrayNotReady => "значка нет: трей не запущен или хост трея его не принял; наличие StatusNotifierWatcher отсюда не видно",
        Key::DoctorSkippedBecause => "проверка не выполнялась: {}",
        Key::DoctorDirConfig => "Каталог конфигурации",
        Key::DoctorDirData => "Каталог данных",
        Key::DoctorDirState => "Каталог состояния",
        Key::DoctorDirLogs => "Каталог журналов",
        Key::DoctorDirRuntime => "Runtime-каталог",
        Key::DoctorYes => "есть",
        Key::DoctorNo => "нет",
        Key::DoctorConfigRecovered => "основной файл не прочитался, документ взят из резервной копии",
        Key::DoctorSessionX11NotNeeded => "сеанс не X11: расширения X11 не требуются",
        Key::DoctorSessionPortalsNotNeeded => "сеанс не Wayland: порталы не требуются",
        Key::DoctorSkipCoreRunning => "ядро запущено: проба портов запрещена, пока оно держит слушатели",
        Key::DoctorSkipNoConfig => "конфигурация не прочитана",
        Key::DoctorSkipDiscoveryOff => "обнаружение выключено в конфигурации",
        Key::DoctorSkipClipboardOff => "общий буфер выключен в конфигурации: слушателя нет",
        Key::DoctorSkipSessionUnsupported => "сеанс не поддерживается: возможностей нет",
        Key::DoctorTrayUnprobed => "не удалось проверить значок в трее: маркер недоступен",
    }
}

/// The English strings.
const fn en(key: Key) -> &'static str {
    match key {
        Key::AudioPlayer => "Audio player",
        Key::AudioHide => "Hide player",
        Key::AudioExpand => "Expand player",
        Key::AudioCollapse => "Collapse player",
        Key::AudioSettings => "Audio settings",
        Key::AudioSystem => "System audio",
        Key::AudioEmpty => "No active audio streams",
        Key::AudioReceiveMode => "Receive",
        Key::AudioShareMode => "Share",
        Key::AudioStartReceive => "Turn receiving on",
        Key::AudioStopReceive => "Stop receiving",
        Key::AudioStartShare => "Turn sharing on",
        Key::AudioStopShare => "Stop sharing",
        Key::AudioPowerReceiveOff => "Receiving is off",
        Key::AudioPowerReceiveOn => "Receiving enabled",
        Key::AudioPowerShareOff => "Sharing is off",
        Key::AudioPowerShareOn => "Sharing enabled",
        Key::AudioPowerHint => "One control to turn sound on or off",
        Key::AudioModeLocked => "Turn system sound off first: the mode changes only while the route is off, so sound is never cut silently.",
        Key::AudioReceiveOn => "Receiving",
        Key::AudioShareOn => "Sharing",
        Key::AudioStateDetails => "Status and details",
        Key::AudioSelectReceiver => "Choose a trusted receiver, then turn sharing on.",
        Key::AudioSharingStopped => "Sharing is off. Turn it on when you are ready.",
        Key::AudioSharingRequested => "Connecting system audio. Sharing has not started yet.",
        Key::AudioSwitchingReceiver => "Switching receiver…",
        Key::AudioReceivingReady => "Receiving is allowed. Waiting for sound from a source.",
        Key::AudioPlayerMixAllHint => "Mix all: every source plays together. Click to emphasize the computer you control (Follow focus).",
        Key::AudioPlayerFollowFocusHint => "Follow focus: the computer you control is louder; other sources are quieter. Click to mix all sources without attenuation.",
        Key::AudioPlayerModeUnavailable => "Change the mode on a connected receiver after its settings are known and the current request finishes.",
        Key::AudioPermissionDefault => "Use shared consent",
        Key::AudioPermissionDeny => "Deny",
        Key::AudioPermissionAllow => "Allow",
        Key::AudioSystemConsentRequired => "On the receiving computer, choose “Receive” and click “Turn receiving on”. If receiving is already on, check explicit denies for the sending computer in Advanced settings.",
        Key::AudioUnavailable => "Audio control is unavailable. Start the Bifrost service and check the connection.",
        Key::AudioPrevious => "Previous track",
        Key::AudioPlay => "Play",
        Key::AudioPause => "Pause",
        Key::AudioNext => "Next track",
        Key::AudioSeek => "Seek in track",
        Key::AudioSeekUnavailable => "Seeking is unavailable for this session",
        Key::AudioMute => "Mute this source locally",
        Key::AudioUnmute => "Unmute this source locally",
        Key::AudioGain => "Volume on this computer",
        Key::AudioKeyExpired => "Audio key renewal failed. Turn sharing on again.",
        Key::AudioStop => "Stop audio stream",
        Key::AudioBuffering => "Buffering",
        Key::AudioDegraded => "Degraded audio",
        Key::AudioBackground => "Background stream",
        Key::AudioPrimary => "Primary stream",
        Key::AudioEnabled => "Enable system audio",
        Key::AudioRole => "Audio role",
        Key::AudioListener => "Listener",
        Key::AudioListenerTarget => "Destination",
        Key::AudioNoTarget => "Not selected",
        Key::AudioGroup => "Group ID (32 hexadecimal digits)",
        Key::AudioInvalidGroup => "Enter 32 hexadecimal digits, or leave empty for an automatic group.",
        Key::AudioMode => "Mixing mode",
        Key::AudioMixAll => "Mix all sources",
        Key::AudioFollowFocus => "Follow input focus",
        Key::AudioProfile => "Network profile",
        Key::AudioEthernet => "Ethernet",
        Key::AudioWifi => "Wi-Fi",
        Key::AudioDevices => "Audio devices",
        Key::AudioOutputDevice => "Output device",
        Key::AudioCaptureDevice => "System capture device",
        Key::AudioMicDevice => "Microphone endpoint",
        Key::AudioDefaultDevice => "System default",
        Key::AudioDefaultCapture => "Default system capture",
        Key::AudioDeviceMissing => "Selected device unavailable",
        Key::AudioDeviceListIncomplete => "Device list is incomplete. Refresh before selecting a missing device.",
        Key::AudioRefreshDevices => "Refresh devices",
        Key::AudioOutputFallback => "Allow fallback to default output",
        Key::AudioResume => "Resume system audio after reconnect",
        Key::AudioUdpPort => "UDP port",
        Key::AudioDebounce => "Focus debounce (ms)",
        Key::AudioRamp => "Focus ramp (ms)",
        Key::AudioBackgroundGain => "Background gain (dB)",
        Key::AudioBackgroundMute => "Mute background sources",
        Key::AudioPermissions => "Computers",
        Key::AudioPermissionHint => "Shared consent covers trusted computers. An explicit deny takes priority. Media and microphone controls require separate permission.",
        Key::AudioSendPermission => "Allow sending system audio",
        Key::AudioReceivePermission => "Allow receiving system audio",
        Key::AudioMicSendPermission => "Allow microphone streaming out (unavailable)",
        Key::AudioMicReceivePermission => "Allow microphone streaming in (unavailable)",
        Key::AudioMicControlPermission => "Allow remote microphone mute / PTT control",
        Key::AudioMediaPermission => "Allow remote media controls",
        Key::AudioPeerVolume => "Local receive volume (%)",
        Key::AudioRemovePeer => "Remove audio permissions",
        Key::AudioNoPeers => "No trusted remote computers. Pair a computer first.",
        Key::AudioUntrustedPeer => "Saved peer is no longer trusted; remove its permissions.",
        Key::AudioStart => "Start system audio",
        Key::AudioStopSystem => "Stop system audio",
        Key::AudioMicrophone => "Microphone",
        Key::AudioMicControl => "Enable microphone endpoint control",
        Key::AudioMicPrivacy => "Microphone control can change the endpoint mute state for every application. Selecting a target does not unmute it or grant permission.",
        Key::AudioMicStreamingDeferred => "Microphone streaming and virtual microphone routing are unavailable in this release. No microphone audio is sent by these controls.",
        Key::AudioAllowDefaultMic => "Allow changes to the default microphone",
        Key::AudioMicSavedMute => "Keep microphone muted in saved configuration",
        Key::AudioPttEnabled => "Enable push-to-talk",
        Key::AudioPttHotkey => "PTT hotkey",
        Key::AudioPttTarget => "Pinned trusted microphone target",
        Key::AudioPttPress => "Hold to talk",
        Key::AudioMicStreaming => "Microphone streaming — unavailable",
        Key::AudioExperimentalAcknowledged => "Experimental streaming consent — unavailable",
        Key::AudioVirtualDevice => "Virtual microphone — unavailable",
        Key::AudioPttRelease => "Release all PTT",
        Key::AudioPttReleaseHint => "Emergency release of all GUI and hotkey talk grants. Release a held hotkey before pressing again. An explicitly unmuted microphone stays unmuted.",
        Key::AudioMicMute => "Mute microphone",
        Key::AudioMicUnmute => "Unmute microphone",
        Key::AudioDiagnostics => "Audio",
        Key::AudioWaiting => "Waiting for audio status; controls are unavailable.",
        Key::AudioPending => "Request pending; waiting for the service.",
        Key::AudioRefresh => "Refresh audio status",
        Key::AudioApply => "Apply audio configuration",
        Key::AudioDraftHint => "Edits are a draft. Only a service status confirms activation.",
        Key::AudioDiscard => "Discard changes",
        Key::AudioGainPending => "{desired}% requested · {confirmed}% confirmed",
        Key::GuiQueueFull => "The request queue is full. Wait for the service to answer, then try again.",
        Key::AudioUnsaved => "Unsaved changes · Closing keeps the draft",
        Key::AudioInvalidNumber => "Enter a whole number from {min} to {max}.",
        Key::RenameComputer => "Rename",
        Key::RenameComputerHint => "Double-click the name. Press Enter to save or Esc to cancel.",
        Key::ComputerName => "Computer name",
        Key::InvalidComputerName => "Use 1 to 32 characters without hidden characters or repeated spaces.",
        Key::ComputerRenamed => "Computer renamed",
        Key::LanChoiceChanged => "The network changed. Refresh the list and choose the address again.",
        Key::LanCheckFailed => "Couldn’t check local addresses. Refresh the list.",
        Key::ScanningNetworks => "Checking network adapters…",
        Key::ServiceRestarted => "The service restarted",
        Key::AddressSavedServiceRestarted => "Address saved and service restarted",
        Key::ClipboardPortWaiting => "Couldn’t open the clipboard port. Close other copies of Bifrost. We’ll retry automatically.",
        Key::NetworkWaiting => "Waiting for network",
        Key::SelectedNetworkWaiting => "The selected network is unavailable. Bifrost will reconnect when it returns. To use another network, choose an address in Settings.",
        Key::NetworkPortBusy => "This computer isn’t accepting connections yet. Bifrost will retry. Check the address in Settings and close any other copies of Bifrost.",
        Key::VideoTitle => "Time a crossing from video",
        Key::VideoHelp => "Film the mouse and both displays together. For each crossing, count frames from mouse motion at the edge to the first visible pointer movement on the other display.",
        Key::VideoRate => "Recording frame rate (fps)",
        Key::VideoGaps => "Frame counts, separated by spaces",
        Key::VideoGoal => "Wired LAN goal: 95% of crossings in 30 ms or less. Network round-trip time (RTT) does not measure this.",
        Key::VideoBadRate => "Enter 1 to 10,000 fps. Use the recording rate, not the playback rate.",
        Key::VideoBadInput => "Enter up to 256 whole numbers, zero or higher. Separate crossings with spaces.",
        Key::VideoMore => "Crossings: {}. Enter at least 20 to calculate p95.",
        Key::VideoResult => "Crossings: {} · p95 ≈ {} ms",
        Key::VideoSpread => "Frame resolution alone gives a range of {}–{} ms. This excludes errors in picking the frames.",
        Key::VideoIntersects => "The range spans 30 ms. Record at a higher frame rate to distinguish the result.",
        Key::VideoClear => "Clear samples",
        Key::WorkdayTitle => "Workday",
        Key::WorkdayHelp => "Count edge crossings from this computer. You mark accidental crossings and stuck keys. Counts stay here until you clear them or stop the service.",
        Key::WorkdayBegin => "Start counting",
        Key::WorkdayFinish => "Finish counting",
        Key::WorkdayClear => "Clear results",
        Key::WorkdayLive => "Counting · {} min",
        Key::WorkdayFinished => "Finished · {} min",
        Key::WorkdayTotal => "Edge crossings: {}",
        Key::WorkdayUnwanted => "Accidental: {}",
        Key::WorkdayStuck => "Stuck keys: {}",
        Key::WorkdayMark => "Accidental crossing",
        Key::WorkdayMarkStuck => "Stuck key",
        Key::WorkdayUndo => "Undo mark",
        Key::WorkdayUndoCrossing => "Undo accidental crossing mark",
        Key::WorkdayUndoStuck => "Undo stuck key mark",
        Key::WorkdayNote => "You can correct marks until you finish counting. You can also mark accidental crossings from the tray.",
        Key::WorkdayStale => "The counts have changed. Check the totals and try again.",
        Key::ClipboardWithLink => "Clipboard: link",
        Key::IncomingWebLink => "Incoming link",
        Key::LinkTargetName => "Open on {}",
        Key::LinkOpenOn => "Open on…",
        Key::LinkInvitation => "{} asks you to open a link",
        Key::LinkReview => "Review link",
        Key::LinkSendTo => "Send to: {}",
        Key::LinkAsk => "Send link",
        Key::LinkOpenHere => "Open in browser",
        Key::LinkNeedsLocal => "Return input to this computer first.",
        Key::LinkCopyHint => "The link replaces the text on the other clipboard. Opening a browser requires confirmation there.",
        Key::LinkTrustHint => "Check the address. Open it only if you trust the website.",
        Key::LinkInvalid => "Use one http:// or https:// address up to 2,048 bytes, without spaces, usernames or passwords.",
        Key::LinkExpired => "This link is no longer available. Ask for it again.",
        Key::LinkUnavailable => "Could not send this link. Check the connection and clipboard sharing on both computers.",
        Key::LinkSent => "Link copied to the other computer. Opening it requires confirmation there.",
        Key::LinkDeclined => "Link declined. The text is still on the clipboard.",
        Key::LinkChecking => "Checking the link…",
        Key::LinkOpening => "Passing the link to your system…",
        Key::LinkHandedOff => "Your system accepted the request to open the link.",
        Key::LinkLaunchFailed => "Could not open the browser. Copy the link and open it manually.",
        Key::AlertLink => "A link is waiting for review in Clipboard.",
        Key::EditingShortcuts => "Shortcuts by computer",
        Key::EditingChoose => "Choose a computer to adjust copy, paste and redo.",
        Key::EditingHelp => "Left is what you press, right is what the computer receives. Changes apply on your next crossing. Local Bifrost shortcuts take priority.",
        Key::EditingPaste => "Paste",
        Key::EditingRedo => "Redo",
        Key::EditingKeep => "Unchanged",
        Key::EditingUnsupported => "Update Bifrost to edit these shortcuts.",
        Key::EditingConflict => "A Bifrost shortcut takes priority. The conflicting mapping is inactive. Change the shortcut or reset the mapping.",
        Key::EditingSaved => "Shortcuts saved. Changes apply on your next crossing.",
        Key::AppCrossings => "Crossings by app",
        Key::AppPolicyHelp => "For the active app here. Blocked applies to all edges. Other modes apply only to free edges. Game mode and protected areas still apply.",
        Key::AppNotDetected => "Your system is not reporting the active app. Screen rules still apply.",
        Key::AppIdentifier => "Application name without a path (exe or WM_CLASS)",
        Key::AppUseLast => "Use last window",
        Key::AppBadName => "Enter a name up to 128 bytes, without paths or wildcards.",
        Key::AppEdgeLimit => "You can save 16 applications. Remove an unused rule first.",
        Key::AppEdgeSaved => "Application rules saved.",
        Key::AlertInput => "Input stopped. Open Diagnostics in Bifrost to restore control.",
        Key::AlertPairing => "Pairing request. Open Bifrost to review the computer.",
        Key::AlertFile => "Incoming file. Open Files in Bifrost to accept or decline.",
        Key::WorkspaceProfiles => "Profiles",
        Key::ProfileSubtitle => "screen layouts and settings for each workspace",
        Key::ProfileNew => "Save current setup",
        Key::ProfileName => "Profile name",
        Key::ProfileSave => "Save profile",
        Key::ProfilePreview => "Preview",
        Key::ProfileSaved => "Profile saved on this computer.",
        Key::ProfileApplied => "Profile applied. Control stays on the same computer.",
        Key::ProfileUndo => "Undo changes",
        Key::ProfileApplying => "Checking the result on this computer…",
        Key::ProfileBusy => "Wait for Bifrost to connect and finish saving current settings.",
        Key::ProfileScreensChanged => "Connect the same computers and displays to use this profile.",
        Key::ProfileStale => "The layout or settings changed. Preview the profile again.",
        Key::ProfilePartial => "Some changes were not confirmed. Check the layout and settings before trying again.",
        Key::ProfileAudioSkipped => "Applied without changing the volume of inactive or muted sources.",
        Key::ProfileWriteFailed => "Could not save changes. Check access to your settings and try again.",
        Key::ProfilesUnreadable => "The profiles file is unreadable or uses a different version. It was left untouched.",
        Key::ProfileBookChanged => "The profile list changed. Reopen the Bifrost window.",
        Key::ProfileNameRequired => "Enter a name between 1 and 32 characters.",
        Key::ProfileExists => "That name is already in use. Choose another.",
        Key::ProfilesFull => "There is no room for another profile. Remove one you no longer need.",
        Key::ProfileTooLarge => "This layout is too large to apply. Reduce the number of crossings.",
        Key::ProfileRemove => "Delete “{}”? This will not change your current layout.",
        Key::ProfilePrivacy => "The layout is shared. Pointer speed, crossing rules, volume and appearance change only here. Permissions stay the same.",
        Key::ProfilePreferred => "Preferred controls: {}. Applying will not switch control.",
        Key::ProfileSummary => "Displays: {} · crossings: {} · {}",
        Key::ProfilePointer => "{}: pointer {}%, scroll {}%",
        Key::ProfileVolume => "{}: volume {}% during active playback",
        Key::ProfileMatch => "Matching profile: {}",
        Key::ProfileBefore => "Now",
        Key::ProfileAfter => "After applying",
        Key::ProfileLibrary => "On this computer",
        Key::ProfileEmpty => "Save a layout for home, work or a dock. When the same screens reconnect, Bifrost will offer to restore it.",
        Key::ProfileSample => "Home",
        Key::DragSavedFile => "Drag the file name into a folder to copy it.",
        Key::DragFileCancelled => "Copy not confirmed. The file remains in the received folder.",
        Key::FromFileClipboard => "From clipboard",
        Key::CopyReceivedFile => "Copy file",
        Key::FileNotCopied => "Copy one file, not a path. Cut items and protected selections cannot be used.",
        Key::FileCopyFailed => "Cannot copy this file. Open its folder and copy it there.",
        Key::FileCopyConfirmed => "File copied. Go to the destination folder and press Ctrl+V.",
        Key::EnableFiles => "Enable on this computer",
        Key::DisableFiles => "Turn sharing off",
        Key::Files => "Files",
        Key::FileSubtitle => "one file at a time, up to 512 MiB",
        Key::FilePermission => "File sharing",
        Key::FilePolicy => "Turn on sharing on both computers. You choose whether to accept each file. Clipboard sharing is separate.",
        Key::FileWaitingHere => "Incoming file",
        Key::FileRecipient => "To",
        Key::FileSender => "From",
        Key::FilePeerUnknown => "Peer disconnected",
        Key::FileToSend => "File",
        Key::FileOffline => "Offline. Wait for this computer to reconnect.",
        Key::FilePeerOff => "Turn on file sharing or update Bifrost on this computer.",
        Key::ChooseFile => "Choose file",
        Key::FilePath => "File path",
        Key::FileGoingTo => "Send to {}",
        Key::FileDropHint => "You can also drop a file on a screen on the map. Review the recipient before sending.",
        Key::FilePickWayland => "On Wayland, choose a file or enter its path. Dropping onto the map is unavailable.",
        Key::SendFile => "Send file",
        Key::FilePreparing => "Checking file…",
        Key::FileWaiting => "Waiting for the recipient…",
        Key::FileIncoming => "Accept this file?",
        Key::FileOpening => "Checking the destination…",
        Key::FileSending => "Sending…",
        Key::FileReceiving => "Receiving…",
        Key::FileConfirming => "Waiting for confirmation that the file was saved…",
        Key::FileSent => "The recipient saved the file.",
        Key::FileSaved => "File saved.",
        Key::FileDeclined => "File declined.",
        Key::FileInbox => "Files go to the Bifrost “received” folder. Existing files are never replaced.",
        Key::FileBytesProgress => "{} of {} bytes · {}%",
        Key::FileBytes => "Size: {} bytes",
        Key::FileDecline => "Decline",
        Key::FileAccept => "Accept and save",
        Key::OpenReceivedFolder => "Open folder",
        Key::FilePicking => "Choosing file…",
        Key::FileOneOnly => "Choose one regular file, not a folder.",
        Key::PickerUnavailable => "The file chooser is unavailable. Enter the full file path.",
        Key::InboxUnavailable => "Could not open the received files folder. Check its permissions.",
        Key::FilesOff => "Turn on file sharing here first.",
        Key::FileNameRejected => "Choose a regular file with a short, portable name and a full path. Shortcuts are not supported.",
        Key::FileSourceFailed => "Cannot read the file. Check permissions and choose a regular file, not a link.",
        Key::FileChanged => "The file changed in transit. Save your changes and send it again.",
        Key::FileLimit => "The file exceeds 512 MiB or the inbox is full. Keep at most 128 files and 1 GiB in the inbox.",
        Key::FileDisk => "Could not save the file safely. Check folder permissions and free space.",
        Key::FileExists => "That name is already in use. Move the existing file or ask for a different name.",
        Key::FilePeerExists => "The recipient already has that name. Rename your file before sending it again.",
        Key::FilePeerLimit => "The recipient’s inbox is full. Ask them to free up space.",
        Key::FilePeerFailed => "The other computer stopped the transfer. Check the message there.",
        Key::FileUnknown => "No confirmation. Check the recipient’s folder before sending again.",
        Key::FileStale => "This transfer has changed or finished. Check its current status.",
        Key::FileTimeout => "The transfer timed out. Check the connection before trying again.",
        Key::FileBusy => "Computer busy. Wait for the current transfer to finish and try again.",
        Key::FileUnavailable => "Connect a second computer and enable file sharing on both.",
        Key::FileCancelled => "Transfer cancelled.",
        Key::FileSettingsFailed => "Could not save the permission. Check your settings and try again.",
        Key::FileNetwork => "File connection unavailable. Check your network and firewall permissions.",
        Key::InputLanguage => "Input language",
        Key::SeparateLanguages => "Independent",
        Key::IndicateLanguage => "Show differences",
        Key::ShareLanguage => "Shared",
        Key::ShareLockState => "Match Caps Lock and Num Lock",
        Key::SeparateLanguagesHelp => "Each computer keeps its own layout.",
        Key::IndicateLanguageHelp => "Show RU or EN briefly if the languages differ. Enable this on both computers.",
        Key::ShareLanguageHelp => "Choose Shared on both computers. If the language cannot be changed, the local layout stays in use.",
        Key::KwinLanguageHelp => "Choose Shared on both computers. KDE needs a global layout, not a per-window layout.",
        Key::LanguageUnavailable => "Bifrost cannot check the layout here. Switch languages as usual.",
        Key::ActivitySource => "Control",
        Key::ActivityManual => "Manual",
        Key::ActivityAuto => "On activity",
        Key::ActivityHelp => "Press and release a key, click or move the pointer here to take control. Turn this on separately on each computer.",
        Key::ActivityBlocked => "Local input detection or control permission is unavailable. Switch manually.",
        Key::QuickClipboard => "Quick clipboard",
        Key::QuickClipboardUse => "Use the arrows to select. Enter copies plain text. Paste it in the app you want.",
        Key::QuickClipboardOffline => "Start Bifrost to see this computer’s history.",
        Key::QuickClipboardLoading => "Loading history…",
        Key::ClipboardSendProgress => "Sending text. Waiting for the other computer…",
        Key::ClipboardCopyProgress => "Writing to the local clipboard…",
        Key::FindClipboard => "Search text or computer",
        Key::ClipboardSearching => "Searching history…",
        Key::ClipboardNothingFound => "No matches. Try a different search.",
        Key::ClipboardSearchFailed => "Search could not finish. Try again.",
        Key::ClipboardTargetUnavailable => "this computer is offline or no longer paired. Check the connection.",
        Key::ClipboardTargetTimeout => "no confirmation. Check the clipboard on the other computer.",
        Key::ClipboardTargetFailed => "check the connection and turn on sharing on both computers.",
        Key::FindClipboardReset => "Clear search",
        Key::PauseClipboard => "Pause sharing",
        Key::PauseClipboardFor => "Pause clipboard for {} min",
        Key::ResumeClipboard => "Resume clipboard sharing",
        Key::ClipboardPaused => "Clipboard sharing paused. {} min left.",
        Key::ClipboardPauseNote => "History is still available here. New copies won’t be shared. Restarting the service ends the pause.",
        Key::ClipboardResumeFailed => "Sharing could not resume. Check the address and port in Diagnostics, then try again.",
        Key::ClipboardPauseRetry => "Clipboard sharing is paused. Resume it to send text.",
        Key::ClipboardCopyQueued => "Text was handed to the service. This version cannot confirm a clipboard write.",
        Key::ClipboardCopyFailed => "The clipboard didn’t accept the text. Close any app holding it open and try again.",
        Key::ClipboardCopySuperseded => "A newer copy took its place. Select the text again.",
        Key::ClipboardCopyTimeout => "Clipboard write not confirmed. Check the clipboard before pasting.",
        Key::ClipboardHistoryMissing => "That item is no longer in history. Choose another.",
        Key::ZoomInMap => "Zoom in on map",
        Key::ZoomOutMap => "Zoom out on map",
        Key::BridgeFromTo => "Crossing between {} and {}",
        Key::MapScreenLabel => "{} · display {} · {}",
        Key::MapScreenHelp => "Enter opens properties. Arrow keys move the computer; Shift increases the step.",
        Key::NoticeDismiss => "Dismiss: {}",
        Key::ChooseDiscovered => "Connect to {}",
        Key::FirstRunHint => "Open Bifrost on the other computer on the same local network.",
        Key::GuideFind => "Connect another computer",
        Key::GuideFindHint => "Open Bifrost on both computers on the same local network. Choose the other computer below.",
        Key::GuideManual => "Enter an address manually",
        Key::GuideNearby => "Back to nearby computers",
        Key::GuideRequest => "Connection request",
        Key::GuideAcceptHint => "Accepting the request doesn’t grant control. You’ll compare codes first.",
        Key::GuideCompare => "Compare the six digits",
        Key::GuideCompareHint => "Compare the codes on both screens. Confirm on both computers only if they match. Otherwise, choose No.",
        Key::GuideWaiting => "Wait for the other computer to confirm",
        Key::GuideSideHelp => "Choose a side relative to this screen. You can adjust the layout on the map later.",
        Key::GuideWaitingForPeer => "Pairing was saved. Waiting for the other computer to connect and report its displays.",
        Key::GuideOtherControls => "Continue on the computer with control or take control here.",
        Key::GuideChooseAgain => "Change side",
        Key::GuideWaitLayout => "Saving the screen layout…",
        Key::GuideCheck => "Check crossing",
        Key::GuideCheckHelp => "Move the pointer across and back to check the connection. The layout won’t change.",
        Key::GuideOut => "Cross to the other screen",
        Key::GuideLeaveLeft => "Move the pointer through the left edge to {}.",
        Key::GuideLeaveRight => "Move the pointer through the right edge to {}.",
        Key::GuideLeaveTop => "Move the pointer through the top edge to {}.",
        Key::GuideLeaveBottom => "Move the pointer through the bottom edge to {}.",
        Key::GuideReturn => "Now come back",
        Key::GuideCheckTime => "{} s left. Returning with a button or shortcut doesn’t count.",
        Key::GuideCompleted => "You crossed and came back",
        Key::GuideOptional => "You’re ready to work. Clipboard sharing, audio and starting at login are optional.",
        Key::GuideSkip => "Go to map",
        Key::GuideStep => "Step {} of 4",
        Key::GuideControls => "You can receive input here. Continue on the other computer to send input.",
        Key::GuideConnection => "Connection setup",
        Key::GuideWaitAccess => "Restore keyboard and mouse access first.",
        Key::GuideStartCheck => "Start check",
        Key::GuideNeedsPeer => "Other computer",
        Key::AdviceOffline => "{} is offline. You can’t switch there yet. Bifrost will try to reconnect automatically.",
        Key::AdviceUnpaired => "{} isn’t responding. Check that the other computer is still paired.",
        Key::AdviceInput => "Input could not be restored. Restart input to control other computers again.",
        Key::AdvicePortalDenied => "The desktop denied remote control. Check its permissions and restart input.",
        Key::AdvicePortalWaiting => "The desktop is asking for remote control access. Review the request on this screen.",
        Key::AdvicePortalMissing => "The desktop does not provide input access. Sign in to a session that supports remote control.",
        Key::AdviceReceiveOnly => "This computer can receive input but can’t send it. Use the other computer’s keyboard and mouse.",
        Key::AdviceNoCapture => "This computer can’t send input. Check keyboard and mouse permissions.",
        Key::AdviceNoInject => "This computer can’t receive input. Allow remote control on this computer.",
        Key::AdviceControl => "Another computer has control. Take control to switch away from this screen.",
        Key::AdviceEmergency => "The emergency shortcut is unavailable. Use the mouse to return and try another shortcut.",
        Key::AdviceGuard => "Edge crossings are paused. Choose a computer in the tray or change Game mode.",
        Key::AdviceFullscreen => "A full-screen app paused edge crossings. Leave full screen or switch using the tray.",
        Key::AdviceRetry => "A crossing failed. Check that the other computer allows control, move away from the edge and try again.",
        Key::AdviceLocalClipboard => "Clipboard sharing is off here. Turn it on at both ends to share.",
        Key::AdviceClipMissing => "Clipboard sharing is unavailable in this session. Check desktop permissions.",
        Key::AdviceNoLink => "These screens are not linked. Choose where the other computer is to set up a crossing.",
        Key::AdviceWaitForScreen => "A display is missing. Check that it’s on. Crossing resumes when the display returns.",
        Key::AdviceEnableBridge => "Crossing is disabled between these screens. Select the bridge on the map to enable it again.",
        Key::AdviceSide => "Where is {}?",
        Key::AdviceMap => "Open map",
        Key::AdviceNoRoute => "These screens are not linked. Place them next to each other on the map to set up a crossing.",
        Key::CheckComputer => "Check this computer",
        Key::ScanBusy => "Checking…",
        Key::ScanHelp => "This check won’t change settings or request keyboard or mouse access.",
        Key::ScanNotReady => "The check didn’t finish. Try again. If it still fails, restart Bifrost.",
        Key::LastScan => "Last check",
        Key::ScanCount => "Passed: {} · Skipped: {} · Need attention: {}",
        Key::ScanDetails => "All results and technical details",
        Key::ScanUndecided => "No conclusive result. Check again once the service is running.",
        Key::ScanSession => "Control may be unavailable. Start Bifrost in a graphical session that supports input devices.",
        Key::ScanPermissions => "Some input features may be unavailable. Check remote control permissions in your desktop settings.",
        Key::ScanPorts => "A network channel is unavailable. Check your address in Settings and close other apps using the same port.",
        Key::ScanClock => "An incorrect clock can interrupt connections. Check the time on this computer.",
        Key::ScanTray => "The tray icon may be unavailable. Open Bifrost from your apps menu.",
        Key::ScanUpdateKey => "Updates cannot be verified. Reinstall Bifrost from an official source.",
        Key::ScanPrivate => "Saved data may not be private. Check the permissions on your profile files. Don’t share them.",
        Key::ScanConfig => "Some settings could not be read. Check your profile and its backup before making changes.",
        Key::ScanDetailsHint => "Open the details for the cause and check access to the app’s data.",
        Key::ReduceMotion => "Reduce motion",
        Key::SystemReducesMotion => "The system is reducing motion.",
        Key::SystemTheme => "System",
        Key::EdgesPaused => "Crossings paused · {} min",
        Key::PauseCrossings => "Pause crossings",
        Key::PauseCrossingsFor => "Pause crossings for {} min",
        Key::ResumeCrossings => "Resume crossings",
        Key::ResumeCrossingsHint => "Manual switching and return are still available. Edge rules and game mode still apply after the pause.",
        Key::QuitDesktop => "Quit Bifrost",
        Key::QuitDesktopHint => "Closes the window and tray and stops input and audio on this computer. Closing just the window keeps the service running.",
        Key::PauseBlocksTrial => "Resume crossings in the tray or Settings before trying this edge.",
        Key::BridgeDesktop => "{} ↔ {}\nThe outer edges of both desktops are linked automatically.",
        Key::RenameNotSaved => "Name not saved. Check that you can write settings and try again.",
        Key::SettingsBusy => "Another window is trying a setting or a save is in progress. Try again in a few seconds.",
        Key::PreferenceNotSaved => "Settings were not saved. Check free disk space and write permissions, then try again.",
        Key::PointerSpeed => "Pointer speed",
        Key::PointerSlower => "Slower",
        Key::PointerFaster => "Faster",
        Key::PointerRulerHint => "Move along the ruler. The top dot shows your original movement. The bottom dot shows the selected speed before adjusting for screen size.",
        Key::MatchPointerDistance => "Match physical distance",
        Key::MatchPointerHint => "The pointer travels about the same distance on both screens. If a size is unknown, only the slider applies.",
        Key::ScrollOptions => "Scrolling",
        Key::ScrollSpeed => "Scroll speed",
        Key::ReverseVertical => "Reverse vertical scrolling",
        Key::ReverseHorizontal => "Reverse horizontal scrolling",
        Key::PointerTrial => "Trying for {} more seconds. Then the previous settings return.",
        Key::PointerOffline => "To try it, connect this computer and take control here.",
        Key::PointerRange => "Speed is out of range. Reset the setting and try again.",
        Key::PointerSaved => "Speed and scrolling saved for this computer.",
        Key::PointerReverted => "Previous mouse settings restored.",
        Key::PointerTryActive => "Move to the selected computer to try the settings for 45 seconds.",
        Key::EnablePeerClipboard => "Turn on clipboard sharing on {}.",
        Key::CoreRestartForTools => "Restart Bifrost so the window and service use the same version.",
        Key::DisplayProperties => "Display properties",
        Key::AlignTransition => "Set up crossing",
        Key::AlignHelp => "Drag the marks to where the pointer should cross. Use the arrow keys to fine-tune.",
        Key::AlignMeasured => "The crossing uses the physical sizes of both screens.",
        Key::AlignEstimated => "A screen size is unknown. The marks use relative positions. You can set the diagonal in display properties.",
        Key::AlignDesktop => "Saving will link these displays instead of the entire desktop.",
        Key::TryTransition => "Try it",
        Key::UndoTrial => "Cancel trial",
        Key::Readjust => "Adjust",
        Key::KeepTrial => "Save crossing",
        Key::TrialTime => "Reverts in {} s",
        Key::TrialReady => "Move the pointer across the marked edge to the other screen.",
        Key::TrialAway => "The pointer is on the other screen. Come back across the same edge.",
        Key::TrialReturned => "You crossed and came back. Did the pointer appear where you expected?",
        Key::TrialExpired => "Time ran out. Your previous crossing is back. You can try again.",
        Key::TrialEnded => "The trial stopped. Check the connection and screen positions, then start again.",
        Key::TrialUndone => "Previous crossing restored",
        Key::TrialBusy => "Finish the other trial or wait for the map to save.",
        Key::TrialNoLink => "Testing needs a two-way crossing. Connect both screens and check the bridge on the map.",
        Key::TrialDesktopSplit => "This bridge spans multiple displays. Place the two screens next to each other on the map first.",
        Key::TrialOtherPair => "Start setup on one of the two linked computers.",
        Key::TrialSpan => "Not enough space to cross. Move the marks closer to the middle, away from other bridges.",
        Key::TrialBlocked => "Return control to this computer and make sure crossings are not paused.",
        Key::ShowGuides => "Show marks on screens",
        Key::GuidesUnavailable => "Neither display confirmed a mark. Adjust the marks here and test the crossing with your mouse.",
        Key::GuideHereUnavailable => "This screen can’t show a mark. Adjust it here and test the crossing with your mouse.",
        Key::GuidePeerUnavailable => "The other screen did not confirm its mark. Check its Bifrost version and edge effects.",
        Key::FindCursor => "Find cursor",
        Key::CursorUnavailable => "Couldn’t highlight the pointer. Check the connection. Wayland may not report its position.",
        Key::LocatedCursor => "Pointer highlighted",
        Key::NoKeyAssigned => "Not assigned",
        Key::DisableShortcut => "Disable",
        Key::AudioSharing => "Sharing system audio to",
        Key::AudioReceiving => "Receiving system audio from",
        Key::AudioSystemCaptureActive => "System audio capture active",
        Key::AudioSystemCaptureInactive => "System audio capture inactive",
        Key::AudioSendingUnknown => "System audio sending state unknown for",
        Key::AudioNotSending => "System audio is not being sent to",
        Key::AudioMicControlActive => "Microphone endpoint control active",
        Key::AudioMicCaptureActive => "Microphone capture active",
        Key::AudioMicMuted => "Microphone muted",
        Key::AudioMicNotMuted => "Microphone not muted",
        Key::AudioPttPressed => "PTT pressed",
        Key::AudioNativePttArmed => "Native PTT is armed for a new press",
        Key::AudioNativePttNeedsRelease => "Native PTT is not armed",
        Key::AudioNativePttArmHint => "Release the PTT key, then press again to talk. Press and release it once to arm if needed. On Windows, use the configured non-modifier key.",
        Key::AudioNativePttUnavailable => "Native PTT is unavailable",
        Key::AudioNativePttUnknown => "Native PTT arming state is unknown",
        Key::AudioNativePttHostClockUnavailable => "Native PTT is unavailable: host clock unavailable",
        Key::AudioNativePttPortalFreshnessUnverifiable => "Native PTT is unavailable: shortcut portal present, but event freshness cannot be verified",
        Key::AudioNativePttRegistrationUnavailable => "Native PTT is unavailable: shortcut registration unavailable",
        Key::AudioIdle => "No active system audio sessions",
        Key::AudioStateIdle => "Idle",
        Key::AudioStateConsent => "Awaiting consent",
        Key::AudioStatePreparing => "Preparing",
        Key::AudioStateCommit => "Awaiting commit",
        Key::AudioStatePath => "Validating network path",
        Key::AudioStateRunning => "Running",
        Key::AudioStateRebuffering => "Rebuffering",
        Key::AudioStateDevicePaused => "Device paused",
        Key::AudioStateStopping => "Stopping",
        Key::AudioStateFailed => "Failed",
        Key::AudioUnknown => "Unknown / unavailable",
        Key::TrayAudioPlayer => "Audio player",
        Key::TrayAudioSettings => "Audio settings",
        Key::TrayAudioStopAll => "Stop all audio",
        Key::TrayAudioMuteReceive => "Mute received audio",
        Key::TrayAudioMuteMicrophone => "Mute microphone",
        Key::TrayAudioReleasePtt => "Release all microphone PTT",
        Key::TrayAudioUnavailable => "Audio unavailable",
        Key::TrayAudioSharing => "Sharing system audio to",
        Key::TrayAudioReceiving => "Receiving system audio from",
        Key::TrayAudioMicrophoneControl => "Microphone control active",
        Key::TrayAudioCaptureActive => "Microphone capture active",
        Key::TrayAudioFault => "Audio fault",
        Key::TrayAudioIdle => "Audio idle",
        Key::AudioConsentRequired => "Both computers must explicitly allow this audio operation.",
        Key::AudioRoleConflict => "Audio roles conflict. Check Source and Listener settings.",
        Key::AudioUnsupportedBackend => "This audio backend does not support the requested operation.",
        Key::AudioNoUdpPath => "No audio UDP path. Check the network and firewall.",
        Key::AudioPathNone => "No UDP path observation was reported for {peer}.",
        Key::AudioPathNoPackets => "No authenticated UDP packets from {peer}.",
        Key::AudioPathPeerProbes => "No UDP probes from {peer}.",
        Key::AudioPathResponses => "No UDP probe responses from {peer}.",
        Key::AudioPathAuthentication => "UDP packets for the path to {peer} did not authenticate.",
        Key::AudioPathPorts => "{peer} · Local UDP {local} · Peer UDP {remote}",
        Key::AudioPathFirewall => "If a firewall blocks this path, allow UDP {port} on Listener {listener} from {source} only. Bifrost does not change firewall rules.",
        Key::AudioPathUnavailable => "No audio path",
        Key::AudioDeviceUnavailable => "The audio device is unavailable. Select an available device.",
        Key::AudioVirtualMicMissing => "A supported virtual microphone is not available.",
        Key::AudioConfigWrite => "Audio configuration could not be saved. No activation is confirmed.",
        Key::AudioRevisionConflict => "Audio settings changed elsewhere. Refresh before applying again.",
        Key::AudioStaleMedia => "The media session changed. Refresh before controlling playback.",
        Key::AudioUnsupportedCommand => "This media command is not supported.",
        Key::AudioInvalidConfig => "Audio configuration is invalid. Check IDs, roles and permissions.",
        Key::AudioCapabilityCapture => "System capture",
        Key::AudioCapabilityRender => "Audio output",
        Key::AudioCapabilityMute => "Microphone endpoint mute",
        Key::AudioCapabilityPtt => "Global PTT",
        Key::AudioCapabilityMedia => "Media sessions",
        Key::AudioAvailable => "Available",
        Key::AudioUnsupported => "Unsupported",
        Key::AudioReasonFeature => "Audio feature is not built",
        Key::AudioReasonPlatform => "Not supported on this platform",
        Key::AudioReasonOs => "Operating system is too old",
        Key::AudioReasonExclusion => "Safe process exclusion is unavailable",
        Key::AudioReasonRelease => "PTT release observation is unavailable",
        Key::AudioReasonServer => "Audio service is unavailable",
        Key::AudioReasonPermission => "Permission denied",
        Key::AudioReasonDevice => "Device disconnected",
        Key::AudioReasonSelection => "No device selected",
        Key::AudioReasonWorker => "Audio worker is unavailable",
        Key::AudioHealthCounters => "Received / lost / late / concealed / underruns / discontinuities / limited",
        Key::AudioAdvanced => "Advanced",
        Key::AudioDetails => "Details",
        Key::AudioUseThisListener => "Use this computer as the listener",
        Key::AudioMixAllHint => "All authorized sources are mixed together.",
        Key::AudioFollowFocusHint => "The focused computer is the primary source; others play in the background.",
        Key::AudioEthernetHint => "The wired profile targets lower latency on a stable network.",
        Key::AudioWifiHint => "The wireless profile tolerates more jitter and may add latency.",
        Key::AudioListenerFrom => "Listener for",
        Key::AudioMicControlInactive => "Microphone endpoint control inactive",
        Key::AudioMilliseconds => "ms",
        Key::Pairs => "Pairs",
        Key::Keys => "Keys",
        Key::Clipboard => "Clipboard",
        Key::Diagnostics => "Diagnostics",
        Key::Settings => "Settings",
        Key::Autostart => "Start at login",
        Key::LanDiscovery => "LAN discovery",
        Key::PairingRequests => "Accept pairing requests",
        Key::PairingRequestWants => "{} wants to connect",
        Key::PairingRequestWaiting => "Waiting for {} to respond…",
        Key::PairingRequestAccept => "Accept",
        Key::PairingRequestDecline => "Decline",
        Key::PairingRequestDeclined => "The pairing request was declined.",
        Key::PairingRequestTimeout => "No response received. Try again later.",
        Key::PairingRequestBusy => "The other computer is busy pairing. Try again later.",
        Key::PairingRequestDisabled => "The other computer does not accept pairing requests.",
        Key::PairingRequestFailed => "Could not send the pairing request.",
        Key::PairingRequestLegacy => "Open the pairing window on {}.",
        Key::PairingRequestIncoming => "Pairing request",
        Key::PairingRejected => "Pairing was declined.",
        Key::PairingFailed => "Could not complete pairing.",
        Key::PairingSavedLinkFailed => "Pairing was saved, but the connection could not start. Try connecting again.",
        Key::PendingLayoutUnresolved => "Pending layout edit needs manual resolution; its file was preserved",
        Key::PendingLayoutWriteFailed => "Could not finish the pending layout edit; try again.",
        Key::LayoutWriteFailed => "Could not save the layout; try again.",
        Key::GameMode => "Game mode",
        Key::GameGuardAuto => "Auto",
        Key::GameGuardApps => "Applications",
        Key::GameGuardAlways => "Always",
        Key::GameGuardOff => "Off",
        Key::GameGuardBlockApps => "Block for apps (comma-separated)",
        Key::GameGuardAllowApps => "Allow for apps (comma-separated)",
        Key::GameGuardAddCurrent => "Add current application",
        Key::GameGuardSave => "Save game mode",
        Key::GameGuardWayland => "Automatic detection is unavailable on Wayland",
        Key::GameGuardHelp => "Blocks edge switching only. Explicit switches and emergency release always work. Ctrl+Alt+Shift+G: auto / always.",
        Key::NearbyComputers => "Computers on your network",
        Key::NoNearbyComputers => "No new computers found. You can still connect by address.",
        Key::DiscoveryDisabled => "Discovery is off in Settings. You can still connect by address.",
        Key::DiscoveryExplanation => "Find computers on your local network. Pairing still requires comparing the code on both screens.",
        Key::PairingWindowOpen => "Pairing window open",
        Key::PairingWindowClosed => "Open the pairing window",
        Key::UnknownSystem => "OS not reported",
        Key::PhantomNotPaired => "Not paired",
        Key::PhantomDisplaysUnknown => "Displays not yet known",
        Key::HideDiscovered => "Hide",
        Key::HiddenDiscovered => "Hidden",
        Key::ShowDiscovered => "Show again",
        Key::WhoThisComputerTrusts => "who this computer trusts",
        Key::TheInputServiceSHotkeys => "the input service's hotkeys",
        Key::CopyHerePasteThere => "copy here, paste there",
        Key::AReportForTroubleshooting => "a report for troubleshooting",
        Key::AddressAndService => "address and service",
        Key::ThemeAndBackground => "theme and background",
        Key::AppearanceLinks => "Links",
        Key::AppearanceClouds => "Clouds",
        Key::AppearanceCursor => "Cursor",
        Key::Left => "Left",
        Key::Right => "Right",
        Key::Top => "Top",
        Key::Bottom => "Bottom",
        Key::State => "state",
        Key::Layout => "layout",
        Key::TakeControl => "take control",
        Key::GiveControlBack => "give control back",
        Key::OpenThePairingWindow => "open the pairing window",
        Key::ConnectByAddress => "connect by address",
        Key::AnswerThePairing => "answer the pairing",
        Key::SaveTheLayout => "save the layout",
        Key::TheClipboard => "the clipboard",
        Key::TheEdgeEffects => "the edge effects",
        Key::RemoveAComputerFromThePair => "remove a computer from the pair",
        Key::SaveTheDiagnostics => "save the diagnostics",
        Key::ForgetThePortalGrants => "forget the portal grants",
        Key::StartTheInputServiceAgain => "start the input service again",
        Key::StopTheService => "stop the service",
        Key::Done => "Done: {}",
        Key::Failed => "Failed: {}",
        Key::TheSettingsWereNotReadTheDefaultsAreShown => "the settings were not read ({}); the defaults are shown",
        Key::ComputerNamed => "computer {}",
        Key::TheServiceHasNotAnsweredYet => "the service has not answered yet",
        Key::TheServiceIsStopped => "The service is stopped",
        Key::TheServiceIsStopping => "The service is stopping",
        Key::Request => "request",
        Key::CouldNotStartTheService => "Could not start the service: {}",
        Key::CouldNotStartTheService2 => "could not start the service ({})",
        Key::TheServiceDidNotAnswerInSeconds => "The service did not answer in {seconds} s",
        Key::PairingOffersACodeToCompare => "Pairing: {} offers a code to compare",
        Key::PairingCancelled => "Pairing cancelled: a newer attempt started. The old code is no longer valid.",
        Key::WithoutAName => "without a name",
        Key::TheServiceSentAnUnexpectedFrame => "The service sent an unexpected frame ({})",
        Key::LayoutRevisionFrom => "Layout: revision {} from {}",
        Key::LayoutRevisionIsOlderThanTheCurrentThePreviousOneWasKept => "Layout: revision {} is older than the current {} — the previous one was kept",
        Key::LayoutReceivedRevisionFromMembers => "Layout received: revision {} from {}, {} members",
        Key::ThePairingWindowIsOpenS => "The pairing window is open: {} ({} s)",
        Key::ThePairingWindowIsClosed => "The pairing window is closed",
        Key::ComputerTitle => "Computer",
        Key::AnAnswerToAnUnknownRequest => "An answer to an unknown request ({})",
        Key::NameIsPaired => "{name} is paired",
        Key::TheServiceIsNotAnswering => "The service is not answering",
        Key::TheServiceIsRunning => "The service is running",
        Key::TheServiceIsNotRunning => "The service is not running",
        Key::NoDataFromTheService => "No data from the service",
        Key::InputHere => "Input here",
        Key::PreparingTheSwitch => "Preparing the switch…",
        Key::TheOtherComputer => "the other computer",
        Key::InputOnPeer => "Controlling {peer}",
        Key::ReceivingInput => "Receiving input from {peer}",
        Key::ControlledElsewhere => "{peer} has control",
        Key::ReturningInput => "Returning control…",
        Key::ClaimInput => "Take control",
        Key::ReturnInput => "Return control here",
        Key::DisableClipboard => "Turn off clipboard sharing",
        Key::FastConnection => "Fast connection",
        Key::NormalConnection => "Normal connection",
        Key::SlowConnection => "High network delay",
        Key::UnevenConnection => "Network delay varies",
        Key::InputStoppedBecauseOfAnError => "Input stopped because of an error",
        Key::InputTheServiceReportedAnUnknownStateOther => "Input: the service reported an unknown state ({other})",
        Key::Layout2 => "layout {}",
        Key::Connected => "Connected",
        Key::Disconnected => "Disconnected",
        Key::LinkIsInactiveTheDisplayWasNotFound => "Link {} is inactive: the display was not found",
        Key::LinkIsInactiveDisplayWasNotFound => "Link {} is inactive: display «{}» was not found",
        Key::TheDisplaysHaveNotArrivedYet => "displays not detected",
        Key::NobodyYetOpenThePairingWindow => "Nobody yet: open the pairing window",
        Key::Online => "online",
        Key::Offline => "offline",
        Key::OwnsTheKeyboard => "owns the keyboard",
        Key::DoesNotOwnTheKeyboard => "does not own the keyboard",
        Key::Unknown => "unknown",
        Key::NoDataFromTheService2 => "no data from the service",
        Key::TheOwnerSSession => "the owner's session {}",
        Key::ThisComputerTitle => "This computer",
        Key::NoOwner => "no owner",
        Key::TheInputServiceIsStopped => "The input service is stopped",
        Key::WaylandInputDisconnected => "Wayland ended the input session. Reconnect to receive input again.",
        Key::NoEmergencyKeyTheKeyboardCanOnlyBeReleasedWithTheMouseHere => "No emergency key: the keyboard can only be released with the mouse here",
        Key::PhysicalInputHereDoesNotEndTheSessionByItselfOnlyTheSourceCanSwitch => "Physical input here does not end the session by itself — only the source can switch",
        Key::TheSharedClipboardIsUnavailable => "The shared clipboard is unavailable",
        Key::ThisComputerDoesNotAcceptAnAbsolutePointerPosition => "This computer does not accept an absolute pointer position",
        Key::ThisComputerCannotCaptureInput => "This computer cannot capture input",
        Key::ThisComputerCannotInjectEvents => "This computer cannot inject events",
        Key::LimitationOther => "Limitation: {other}",
        Key::ThePortalGrantIsBeingRestoredFromTheSavedTokenNoDialogIsExpected => "The portal grant is being restored from the saved token; no dialog is expected",
        Key::APortalPermissionDialogIsExpectedConfirmItOrThisNodeCannotTakeInput => "A portal permission dialog is expected — confirm it, or this node cannot take input",
        Key::AccessWasDeniedInThePermissionDialogPressForgetThePortalGrantsInTheSettingsAndTryAgain => "Access was denied in the permission dialog. Press «Forget the portal grants» in the settings and try again",
        Key::DesktopPortalsAreUnavailableOnThisSystem => "Desktop portals are unavailable on this system",
        Key::WaylandInputCanOnlyBeCapturedThroughDesktopPortals => "Wayland: input can only be captured through desktop portals",
        Key::LastMessage => "Last message: {}",
        Key::DelayJitterMs => "Network (p95 RTT): {} ms, jitter {} ms",
        Key::ApproxLatencyMs => "≈ {} ms",
        Key::SubMillisecondLatency => "<1 ms",
        Key::NoAddressIsSelectedPickOneInTheListAndPressApplyAgain => "no address is selected — pick one in the list and press «Apply» again",
        Key::TheSettingsDirectoriesAreUnknownRestartTheWindowWithoutSpecialFlags => "the settings directories are unknown — restart the window without special flags",
        Key::TheAddressIsSaved => "The address is saved",
        Key::TheAddressWasNotSaved => "the address was not saved ({})",
        Key::CouldNotStopTheServiceWhy2 => "could not stop the service ({why})",
        Key::CouldNotStartTalkingToTheServiceError => "could not start talking to the service: {error}",
        Key::TheServiceIsAlreadyRunningAndAnswering => "the service is already running and answering",
        Key::ProgramDidNotStopProcessPidCode => "{program} did not stop process {pid} (code {code})",
        Key::Unknown2 => "unknown",
        Key::ProgramDidNotStartError => "{program} did not start: {error}",
        Key::CouldNotWorkOutTheDirectoriesWhy => "could not work out the directories: {why}",
        Key::CouldNotWorkOutTheDirectories => "Could not work out the directories: {}",
        Key::NoCode => "no code",
        Key::NoEmergencyKey => "no emergency key",
        Key::TheSessionCannotBeEndedWithPhysicalInput => "the session cannot be ended with physical input",
        Key::TheSharedClipboardIsUnavailable2 => "the shared clipboard is unavailable",
        Key::NoAbsolutePointer => "no absolute pointer",
        Key::InputCannotBeCaptured => "input cannot be captured",
        Key::EventsCannotBeInjected => "events cannot be injected",
        Key::TheLayoutWasChangedOnAnotherComputer => "the layout was changed on another computer",
        Key::TheLayoutDocumentIsInvalid => "the layout document is invalid",
        Key::ThereIsNoCoordinatorOwner => "there is no coordinator (owner)",
        Key::TheCoordinatorDidNotConfirmTheEdit => "the coordinator did not confirm the edit",
        Key::ThatEditIsGone => "that edit is gone",
        Key::ThisComputerIsNotPaired => "this computer is not paired",
        Key::CouldNotWriteThePeerList => "could not write the peer list",
        Key::TheClipboardDidNotTurnOn => "the clipboard did not turn on",
        Key::CouldNotWriteTheDiagnosticsFile => "could not write the diagnostics file",
        Key::ThePairingCouldNotBeAgreed => "the pairing could not be agreed",
        Key::ThePairingWindowIsAlreadyClosed => "the pairing window is already closed",
        Key::ThePairingWindowIsAlreadyOpen => "the pairing window is already open",
        Key::ThePairingWindowIsNotOpen => "the pairing window is not open",
        Key::TheAddressIsWrong => "the address is wrong",
        Key::ThisPairingIsNoLongerWaitingForAnAnswer => "this pairing is no longer waiting for an answer",
        Key::TakingControlDidNotWork => "taking control did not work",
        Key::TheSwitchDidNotWork => "the switch did not work",
        Key::ThePortalsDidNotAnswer => "the portals did not answer",
        Key::TheInputAgentIsGone => "the input agent is gone",
        Key::TheCoreDidNotUnderstandTheRequest => "the core did not understand the request",
        Key::CodeOther => "code {other}",
        Key::ControlRequestAccepted => "control request accepted",
        Key::ControlWasGivenBack => "control was given back",
        Key::Connecting => "connecting",
        Key::TheAnswerWasSent => "the answer was sent",
        Key::TheLayoutIsSaved => "the layout is saved",
        Key::TheClipboardWasSwitched => "the clipboard was switched",
        Key::TheEdgeEffectsWereSwitched => "the edge effects were switched",
        Key::TheComputerWasRemovedFromThePair => "the computer was removed from the pair",
        Key::ThePortalGrantsWereForgotten => "the portal grants were forgotten",
        Key::TheInputServiceIsStartingAgain => "the input service is starting again",
        Key::TheServiceIsStopping2 => "the service is stopping",
        Key::TheDiagnosticsAreSaved => "the diagnostics are saved",
        Key::ThePairingWindowIsOpen => "the pairing window is open",
        Key::TheCoreAnswered => "the core answered",
        Key::TheLayoutWasChangedOnAnotherComputerDragItAgain => "the layout was changed on another computer — drag it again",
        Key::TheCodesDidNotMatchOrThePartnerRefused => "the codes did not match, or the partner refused",
        Key::PutTheComputerNextToANeighbourWithoutOverlaps => "Put the computer next to a neighbour, without overlaps",
        Key::Saved => "Saved",
        Key::Computer => "computer",
        Key::ComputersFew => "computers",
        Key::ComputersMany => "computers",
        Key::Display => "display",
        Key::DisplaysFew => "displays",
        Key::DisplaysMany => "displays",
        Key::Input => "input",
        Key::ThisComputer => "this computer",
        Key::ThisComputerBackend => "this computer · {backend}",
        Key::InputHere2 => "input here",
        Key::Offline2 => "offline",
        Key::LightTheme => "Light theme",
        Key::DarkTheme => "Dark theme",
        Key::Appearance => "Appearance",
        Key::OpenThePairingWindow2 => "Open the pairing window",
        Key::Remove => "Remove",
        Key::RemoveFromThePairYouWillHaveToPairAgain => "Remove «{}» from the pair? You will have to pair again.",
        Key::YesRemove => "Yes, remove",
        Key::Cancel => "Cancel",
        Key::Empty => "Empty",
        Key::NobodyYetOpenThePairingWindow2 => "Nobody yet: open the pairing window.",
        Key::Emergency => "Emergency",
        Key::TheEmergencyKeyIsUnavailableOnThisSystemTheKeyboardCanOnlyBeReleasedWithTheMouse => "The emergency key is unavailable on this system: the keyboard can only be released with the mouse.",
        Key::AlwaysGivesTheMouseAndKeyboardBackToThisComputerEvenIfTheServiceIsStuck => "Always gives the mouse and keyboard back to this computer — even if the service is stuck.",
        Key::SharedClipboard => "Shared clipboard",
        Key::On => "On",
        Key::Off => "Off",
        Key::Applying => "Applying…",
        Key::ThisSystemCannotCarryTheClipboard => "This system cannot carry the clipboard",
        Key::TextCanBeCopiedOnOneComputerAndPastedOnTheOther => "Text can be copied on one computer and pasted on the other",
        Key::TheSharedClipboardIsOff => "The shared clipboard is off",
        Key::PortalClipboardText => "Sending text",
        Key::PortalClipboardRestricted => "You can receive text. This computer won’t send text without a security label.",
        Key::AllowPortalText => "Allow",
        Key::BlockPortalText => "Block",
        Key::PortalClipboardRisk => "Send text without a security label? Unmarked passwords may reach other computers and clipboard history. Marked secrets are always blocked.",
        Key::TheServiceReportedThatTheSharedClipboardIsUnavailable => "The service reported that the shared clipboard is unavailable",
        Key::WhatIsCarried => "What is carried",
        Key::TextOnlyNoFilesNoImages => "Text only. No files, no images.",
        Key::TextAndImagesNoFiles => "Text and images. No files.",
        Key::Images => "Images",
        Key::ThisSystemCannotSendImages => "This system cannot send images",
        Key::ImagesAreSentAsPngUpToTheConfiguredSizeAndAreNotKeptInHistory => "Images are sent as PNG up to the configured size and are not kept in history",
        Key::TheClipboardNeverReachesTheDiagnosticsReports => "The clipboard never reaches the diagnostics reports",
        Key::Report => "Report",
        Key::SaveTheDiagnostics2 => "Save the diagnostics",
        Key::NoReportHasBeenSavedYet => "No report has been saved yet",
        Key::TheServiceWritesTheReportWithoutKeysAndWithoutTheClipboard => "The service writes the report without keys and without the clipboard",
        Key::Directory => "Directory",
        Key::TheServiceSStateDirectoryIsUnknown => "the service's state directory is unknown",
        Key::StartAgain => "Start again",
        Key::State2 => "State",
        Key::Link => "Link: {}",
        Key::LANAddress => "LAN address",
        Key::AutomaticLan => "Auto (no VPN)",
        Key::AutomaticLanHint => "The service will restart and may switch to another local network.",
        Key::Apply => "Apply",
        Key::AfterApplyTheServiceRestartsOnTheNewAddress => "After «Apply» the service restarts on the new address",
        Key::Service => "Service",
        Key::Version => "Version",
        Key::CheckUpdates => "Check for updates",
        Key::StartupUpdates => "Check on startup",
        Key::UpdateAllComputers => "Update all computers",
        Key::AllowRemoteUpdates => "Allow updates from other computers",
        Key::VersionUnknown => "Version unknown",
        Key::UpdatePending => "Waiting to update",
        Key::UpdateRestarting => "Restarting…",
        Key::UpdateCoreTimeout => "The updated service did not reconnect within 30 seconds. This window will stay open.",
        Key::UpdateDone => "Updated",
        Key::UpdateRefused => "Update refused",
        Key::UpdateUnreachable => "Computer unreachable",
        Key::UpdatePeersFirst => "Other computers update first, then this one. Bifrost will restart; input will return here.",
        Key::RemoteUpdateNotice => "Update request from another computer: {}",
        Key::RemoteUpdateFromVersion => "{} requested an update to version {}",
        Key::RemoteUnpairNotice => "{} removed pairing with this computer",
        Key::PairingMaybeRemoved => "pairing may have been removed on that computer",
        Key::CheckingUpdates => "Checking for updates…",
        Key::UpToDate => "You are up to date",
        Key::UpdateAvailable => "Version {} is available",
        Key::InstallUpdate => "Update",
        Key::UpdateLater => "Later",
        Key::SkipUpdate => "Skip this version",
        Key::UpdateDetails => "Details",
        Key::UpdateConfirm => "Bifrost will restart; input will return to this computer",
        Key::DownloadingUpdate => "Downloading update…",
        Key::UpdateNoPermission => "No write permission in {}: update manually",
        Key::UpdateError => "Could not check for or install the update",
        Key::UpdatePackageManaged => "This install is owned by a package manager ({}): update it with the package manager",
        Key::UpdateStopFailed => "Core or tray did not exit and release IPC within 10 seconds; restart Bifrost manually",
        Key::Restart => "Restart",
        Key::Stop => "Stop",
        Key::TheSettingsWereCreatedAutomaticallyConfigToml2 => "The settings were created automatically (config.toml).",
        Key::Understood => "Understood",
        Key::Portals => "Portals",
        Key::ForgetThePortalGrants2 => "Forget the portal grants",
        Key::TheServiceWillAskForTheGrantsAgain => "The service will ask for the grants again",
        Key::KeyboardShortcut => "keyboard shortcut",
        Key::KeyboardShortcutSaved => "keyboard shortcut saved",
        Key::History => "History",
        Key::Refresh => "Refresh",
        Key::ClearHistory => "Clear history",
        Key::Copy => "Copy",
        Key::Sent => "Sent from here",
        Key::Received => "Received",
        Key::Copied => "Copied here",
        Key::ClipboardHistoryPrivacy => "Up to 30 texts in memory only. Marked secrets are excluded.",
        Key::TheHistoryIsEmptyForNow => "The history is empty for now",
        Key::Transfer => "Transfer",
        Key::HistoryEntryMetadata => "{direction} · {peer_name} · {age} · {size}",
        Key::SendClipboardTo => "Send to…",
        Key::ClipboardSentTo => "Text sent to {target}",
        Key::ClipboardSendFailed => "Could not send to {target}: {detail}",
        Key::ClipboardRouting => "Clipboard",
        Key::ClipboardFollow => "Follow cursor",
        Key::ClipboardBroadcast => "Broadcast",
        Key::ClipboardFollowHint => "Text copied here follows the cursor when it settles. Send a specific item from history.",
        Key::ClipboardBroadcastHint => "Text copied here is sent to every connected trusted computer.",
        Key::ConfirmClearHistory => "Clear history on this computer?",
        // English keeps one plural for every count above one, so the three Russian forms read
        // the same here; `plural_form` only ever picks the first and the last of them.
        Key::JustNow => "just now",
        Key::AMinuteAgo => "a minute ago",
        Key::MinutesAgoOne => "{n} minutes ago",
        Key::MinutesAgoFew => "{n} minutes ago",
        Key::MinutesAgoMany => "{n} minutes ago",
        Key::AnHourAgo => "an hour ago",
        Key::HoursAgoOne => "{n} hours ago",
        Key::HoursAgoFew => "{n} hours ago",
        Key::HoursAgoMany => "{n} hours ago",
        Key::Yesterday => "yesterday",
        Key::DaysAgoOne => "{n} days ago",
        Key::DaysAgoFew => "{n} days ago",
        Key::DaysAgoMany => "{n} days ago",
        Key::BytesAbbreviation => "B",
        Key::KibibytesAbbreviation => "KiB",
        Key::MebibytesAbbreviation => "MiB",
        Key::TheClipboardHistory => "the clipboard history",
        Key::CopyFromTheHistory => "copy from the history",
        Key::ClearTheClipboardHistory => "clear the clipboard history",
        Key::TheClipboardHistoryIsRefreshed => "the clipboard history is refreshed",
        Key::TheTextIsCopied => "plain text is on the local clipboard. Paste it in the app you want.",
        Key::TheClipboardHistoryIsCleared => "the clipboard history is cleared",
        Key::OpenBifrost => "Open Bifrost",
        Key::SendInputTo => "Send input to {}",
        Key::StopTheService2 => "Stop the service",
        Key::QuitTheServiceKeepsRunning => "Close tray (service keeps running)",
        Key::Language => "Language",
        Key::Pairing => "Pairing",
        Key::NextComputer => "Next computer",
        Key::ReturnHere => "Return here",
        Key::SourceLocalSoundReleaseHint => "Return here and Emergency release automatic local silence on the Source without stopping sharing. Also works while input is local, until sharing is turned off and on. An initially muted output stays muted; the microphone is unchanged.",
        Key::ClaimOwnership => "Claim ownership",
        Key::Change => "Change",
        Key::Reset => "Reset",
        Key::PressAShortcutEscCancels => "Press a shortcut. Esc cancels.",
        Key::Unavailable => "Unavailable",
        Key::WaitingForTheServiceStatus => "Waiting for the service status",
        Key::InvalidShortcut => "Invalid shortcut",
        Key::NoAddressIsSelected => "no address is selected",
        Key::PickAnAddressOnTheLocalNetworkInTheSettings => "Pick an address on the local network in the settings.",
        Key::ThisAddressIsTypedOnTheOtherComputerChangeItInTheSettings => "This address is typed on the other computer. Change it in the settings.",
        Key::PairingWindow => "Pairing window",
        Key::LeftS => "] {left} s",
        Key::TellThisAddressToTheOtherComputerSOwnerTheWindowClosesByItself => "Tell this address to the other computer's owner. The window closes by itself.",
        Key::ClosePairingWindow => "Close the pairing window",
        Key::OpenTheWindowOnOneComputerAndTypeTheAddressOnTheOther => "Open the window on one computer and type the address on the other.",
        Key::TheWindowClosesByItselfIn120Seconds => "The window closes by itself in 120 seconds",
        Key::ConnectByAddress2 => "Connect by address",
        Key::TheAddressFromTheOtherComputerSScreen => "The address from the other computer's screen",
        Key::Connect => "Connect",
        Key::Connecting2 => "Connecting…",
        Key::TheOtherComputerSPairingWindowShowsTheAddress => "The other computer's pairing window shows the address",
        Key::PairingCode => "Pairing code",
        Key::LegacyPairingWarning => "LEGACY: weaker pairing-code protection. Verify the computer independently before confirming.",
        Key::IsConnectingDoTheCodesMatch => " is connecting — do the codes match?",
        Key::YesTheyMatch => "Yes, they match",
        Key::No => "No",
        Key::Collapse => "Collapse",
        Key::Details => "Details",
        Key::THISSHA256 => "THIS · SHA-256 {}",
        Key::TheFingerprintsMatchButTheCodesDoNotDoNotAgree => "The fingerprints match but the codes do not — do not agree.",
        Key::ThePairIsMade => "The pair is made",
        Key::NameIsPairedTheTrustIsSavedNoNeedToRepeatThis => "{name} is paired. The trust is saved — no need to repeat this.",
        Key::Done3 => "Done",
        Key::ConnectingToTheOtherComputer => "Connecting to the other computer…",
        Key::WaitingForTheOtherComputerToConnect => "Waiting for the other computer to connect…",
        Key::TheCodeAppearsAfterTheConnection => "The code appears after the connection",
        Key::SixDigitsAppearOnBothScreensAtOnce => "Six digits appear on both screens at once",
        Key::Appearance2 => "Appearance",
        Key::Theme => "Theme",
        Key::Light => "Light",
        Key::Dark => "Dark",
        Key::ASCIIIsoline => "ASCII bridge",
        Key::Line => "Line",
        Key::BackgroundParticles => "Background · particles",
        Key::Gather => "Gather",
        Key::Scatter => "Scatter",
        Key::Still => "Still",
        Key::ParticleSpeed => "Particle speed",
        Key::ASCIIClouds => "ASCII clouds",
        Key::NoClouds => "No clouds",
        Key::EdgeEffects => "Edge effects",
        Key::HideTheCursorWhileInputIsOnAnotherComputer => "Hide the cursor while input is on another computer",
        Key::TheLayoutHasNotArrivedYet => "The layout has not arrived yet",
        Key::AddComputer => "Add computer",
        Key::ContinuePairing => "Continue pairing",
        Key::ClosePanel => "Close panel",
        Key::ArrangeMonitors => "Drag the screens to match your desk. Select a screen or bridge to adjust it.",
        Key::FitMonitors => "Show all displays",
        Key::Start => "Start",
        Key::OnceMore => "Once more",
        Key::EnableBridge => "Enable bridge",
        Key::DisableBridge => "Disable bridge",
        Key::BridgeDisabled => "Bridge manually disabled",
        Key::BridgeShortCandidate => "Short overlap — enable manually",
        Key::BridgeAllSegments => "Applies to all segments of this bridge",
        Key::BridgeProperties => "Bridge properties",
        Key::EdgeBehavior => "Crossings from here",
        Key::ArmEdge => "Allow crossing",
        Key::EdgeFree => "Free",
        Key::EdgeFreeHint => "Cross as soon as the pointer reaches the edge.",
        Key::EdgeSmart => "Smart",
        Key::EdgeSmartHint => "Move across the edge. Skimming along it keeps the pointer here.",
        Key::EdgeResistance => "Resistance",
        Key::EdgeResistanceHint => "Reach the edge, then keep pushing in the same direction.",
        Key::EdgeDwell => "Delay",
        Key::EdgeDwellHint => "Rest the pointer at the edge. Move away to cancel.",
        Key::EdgeShortcut => "Shortcut only",
        Key::EdgeShortcutHint => "Press and release the shortcut at the edge. All keys and mouse buttons must be up to cross.",
        Key::EdgeBlocked => "Blocked",
        Key::EdgeBlockedHint => "Switch using the tray or a shortcut. You can still return to the source screen.",
        Key::EdgeNeedsKey => "Assign Allow crossing in Keys.",
        Key::EdgeMilliseconds => " ms",
        Key::EdgeCorners => "Protect corners",
        Key::EdgeControls => "Protect window buttons",
        Key::EdgeTaskbar => "Taskbar position",
        Key::EdgeNoStrip => "Ignore",
        Key::EdgeTaskbarHint => "The pointer cannot cross through the strip along this side.",
        Key::EdgePortal => "The portal does not report sustained edge contact. Use Free if the system allows outgoing control.",
        Key::EdgeLighter => "Lighter",
        Key::EdgeFirmer => "Firmer",
        Key::EdgeInvalid => "Could not apply this rule. Select a mode again.",
        Key::EdgeLimit => "The 128-rule limit was reached. Reset unused crossings.",
        Key::EdgeStale => "The layout changed. Select the bridge again to check the rule.",
        Key::EdgeSaved => "Crossing rule saved for these screens.",
        Key::BridgeEndpoints => "{} · display {} ↔ {} · display {}",
        Key::BridgeLengths => "Edge lengths, logical pixels: {} / {}",
        Key::DiagonalInches => "Diagonal, inches",
        Key::SizeSource => "Size source",
        Key::SizeSourceAuto => "Auto",
        Key::SizeSourceManual => "Manual",
        Key::SizeSourceUnknown => "Unknown",
        Key::ResetDisplaySize => "Reset size",
        Key::DisplaySizeMapOnly => "Used for the map and pointer calibration. Resolution and system scaling stay unchanged.",
        Key::InvalidDiagonal => "Enter a diagonal from 3 to 120 inches",
        Key::ResizeDisplay => "Resize display",
        Key::ApplyDisplaySize => "Apply size",
        Key::ShiftDragDisplay => "Shift + drag to move this display only",
        Key::DoctorTitle => "Bifrost diagnostics",
        Key::DoctorSummary => "Checks: {} · pass {} · warn {} · fail {} · skipped {} · unknown {}",
        Key::DoctorGroupBuild => "Build",
        Key::DoctorGroupSession => "Session and backend",
        Key::DoctorGroupPaths => "Files and directories",
        Key::DoctorGroupCore => "Core and ports",
        Key::DoctorGroupSystem => "System",
        Key::DoctorStatusPass => "PASS",
        Key::DoctorStatusWarn => "WARN",
        Key::DoctorStatusFail => "FAIL",
        Key::DoctorStatusSkipped => "SKIP",
        Key::DoctorStatusUnknown => "UNKN",
        Key::DoctorBuildVersion => "Version and protocol",
        Key::DoctorBuildVersionDetail => "Bifrost {}, protocol {}.{}, N_max = {}, input frame {} B, clipboard frame {} B, IPC frame {} B, pairing frame {} B",
        Key::DoctorReleaseKey => "Release signing key",
        Key::DoctorReleaseKeyOk => "Ed25519, SPKI {} bytes; updates are verified with this key before download",
        Key::DoctorReleaseKeyBad => "the embedded release signing key is unusable: {}",
        Key::DoctorSessionBackend => "Session and chosen backend",
        Key::DoctorSessionBackendOk => "session {}, backend {}",
        Key::DoctorSessionBackendUnsupported => "session is unsupported: {}",
        Key::DoctorSessionX11 => "X11 extensions",
        Key::DoctorSessionX11Ok => "XTEST, XInput2 and RANDR are present",
        Key::DoctorSessionX11Missing => "missing extensions: {}",
        Key::DoctorSessionX11Skipped => "no X server reachable: extensions were not probed",
        Key::DoctorSessionPortals => "Desktop portals",
        Key::DoctorSessionPortalsDetail => "InputCapture {}, RemoteDesktop {}, Clipboard {}, GlobalShortcuts {}; implementation: {}",
        Key::DoctorSessionPortalsSkipped => "session bus unreachable: portal versions were not read",
        Key::DoctorSessionCapabilities => "Session capabilities",
        Key::DoctorSessionCapabilitiesDetail => "detected: {}; unavailable: {}",
        Key::DoctorWaylandCapabilities => "Session features: {}; unavailable: {}. Receiving requires portal permission. Outgoing input is disabled because physical key state is unknown.",
        Key::DoctorDirPresentOwnerOnly => "{}: owner-only, writable",
        Key::DoctorDirMissing => "{}: missing; the first `bifrost run` creates it",
        Key::DoctorDirNotADirectory => "{}: exists but is not a directory",
        Key::DoctorDirNotWritable => "{}: the owner cannot write (mode {})",
        Key::DoctorDirWiderThanOwner => "{}: reachable by other users (mode {})",
        Key::DoctorUnreadable => "{}: cannot be read: {}",
        Key::DoctorIdentityKey => "Node private key",
        Key::DoctorIdentityKeyOk => "file present, owner-only, {} bytes",
        Key::DoctorIdentityKeyMissing => "no file: this node has not created an identity yet",
        Key::DoctorIdentityKeyInsecure => "the file is readable beyond its owner: core refuses to start",
        Key::DoctorTrustStore => "Trust store",
        Key::DoctorTrustStoreOk => "records {}: active {}, revoked {}",
        Key::DoctorTrustStoreMissing => "no file: no computer is paired",
        Key::DoctorTrustStoreRecovered => "the primary file did not parse, the backup was loaded; records {}: active {}, revoked {}",
        Key::DoctorTrustStoreCorrupt => "the file and its backup are unreadable: {}",
        Key::DoctorConfig => "Configuration file",
        Key::DoctorConfigOk => "config_version {}, document is valid; backup: {}",
        Key::DoctorConfigMissing => "no file: the first `bifrost run` creates it",
        Key::DoctorConfigInvalid => "the document failed validation: {}",
        Key::DoctorConfigErrorParse => "not TOML, an unknown key or a wrong type",
        Key::DoctorConfigErrorIo => "I/O error: {}",
        Key::DoctorConfigErrorMissingVersion => "config_version is missing",
        Key::DoctorConfigErrorUnsupportedVersion => "config_version {} is not supported",
        Key::DoctorConfigErrorInvalid => "{}: expected {}",
        Key::DoctorConfigErrorLocked => "another writer holds the file",
        Key::DoctorConfigErrorOther => "the document cannot be read",
        Key::DoctorCoreRunning => "Running core",
        Key::DoctorCoreRunningYes => "a core answers on the local control channel",
        Key::DoctorCoreRunningNo => "no core is running",
        Key::DoctorCoreRunningUnknown => "the control channel could not be polled: {}",
        Key::DoctorCoreNoRuntimeDirectory => "no usable runtime directory, so there is nobody to ask",
        Key::DoctorCoreNoEndpoint => "the local control channel could not be built",
        Key::DoctorCoreNoRuntime => "the local runtime could not be started",
        Key::DoctorCoreUnexpectedReply => "the control channel answered a different request",
        Key::DoctorCoreTimeout => "the control channel did not answer in time",
        Key::DoctorPorts => "Configured ports",
        Key::DoctorPortsOk => "input {} / clipboard {}; the documented values are {} / {}",
        Key::DoctorPortsCollide => "the input and clipboard ports are the same: {}; the second listener will not start",
        Key::DoctorInputListener => "Input listener",
        Key::DoctorInputListenerOk => "input port {} is free",
        Key::DoctorInputListenerBusy => "port {} cannot be bound: {}",
        Key::DoctorClipboardListener => "Shared clipboard listener",
        Key::DoctorClipboardListenerOk => "clipboard port {} is free",
        Key::DoctorClipboardListenerBusy => "port {} cannot be bound: {}",
        Key::DoctorDiscovery => "Discovery UDP port",
        Key::DoctorDiscoveryOk => "UDP {} is free",
        Key::DoctorDiscoveryBusy => "UDP {} cannot be bound: {}",
        Key::DoctorClock => "Clock",
        Key::DoctorClockOk => "the monotonic clock reads; system time {}",
        Key::DoctorClockNoMonotonic => "the monotonic clock is unavailable: input deadlines cannot be issued",
        Key::DoctorClockWallBeforeRelease => "system time {} is before the first release date: timestamped records will be wrong",
        Key::DoctorAudio => "Audio (configuration only)",
        Key::DoctorAudioDetail => "enabled: {}, role: {}, media port: {}; doctor never probes devices or capabilities",
        Key::DoctorNotApplicable => "not applicable on this OS",
        Key::DoctorNotARegularFile => "not a regular file",
        Key::DoctorRuntimeMissing => "no usable runtime directory: the XDG_RUNTIME_DIR → /run/user/<uid> → /tmp/bifrost-<uid> chain produced nothing",
        Key::DoctorPortalRestore => "Portal tokens",
        Key::DoctorPortalRestoreOk => "file present, owner-only, {} bytes; its content is never read",
        Key::DoctorPortalRestoreMissing => "no file: no portal grant has been stored yet",
        Key::DoctorPortalRestoreInsecure => "the file is readable beyond its owner",
        Key::DoctorTray => "Tray icon",
        Key::DoctorTrayReady => "the icon is on screen: a tray is running and reported ready",
        Key::DoctorTrayNotReady => "no icon: no tray is running or its host did not accept it; StatusNotifierWatcher availability is not observable from here",
        Key::DoctorSkippedBecause => "the check did not run: {}",
        Key::DoctorDirConfig => "Configuration directory",
        Key::DoctorDirData => "Data directory",
        Key::DoctorDirState => "State directory",
        Key::DoctorDirLogs => "Logs directory",
        Key::DoctorDirRuntime => "Runtime directory",
        Key::DoctorYes => "yes",
        Key::DoctorNo => "no",
        Key::DoctorConfigRecovered => "the primary file did not parse, the document came from the backup",
        Key::DoctorSessionX11NotNeeded => "the session is not X11: no X11 extension is required",
        Key::DoctorSessionPortalsNotNeeded => "the session is not Wayland: no portal is required",
        Key::DoctorSkipCoreRunning => "a core is running: probing ports is forbidden while it owns the listeners",
        Key::DoctorSkipNoConfig => "the configuration could not be read",
        Key::DoctorSkipDiscoveryOff => "discovery is off in the configuration",
        Key::DoctorSkipClipboardOff => "the shared clipboard is off in the configuration: there is no listener",
        Key::DoctorSkipSessionUnsupported => "the session is unsupported: there are no capabilities",
        Key::DoctorTrayUnprobed => "the tray marker is inaccessible; icon visibility is unknown",
    }
}
/// The `language` a `gui.toml`'s text names, when it names one.
///
/// The window and the tray read the same file, so this is the one place that knows what
/// its line looks like.
pub fn language_in(text: &str) -> Option<Lang> {
    #[derive(Deserialize)]
    struct GuiToml {
        language: Option<Lang>,
    }
    toml::from_str::<GuiToml>(text)
        .ok()
        .and_then(|gui| gui.language)
}

/// Fills the `{}` holes of `key`'s text, in order.
///
/// A catalogue lookup is not a string literal, so `format!` cannot take it: this is the
/// one formatter the window and the tray use for the strings that carry values.
pub fn fill(lang: Lang, key: Key, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::with_capacity(text(lang, key).len() + 16);
    let mut rest = text(lang, key);
    let mut next = args.iter();
    while let Some(at) = rest.find("{}") {
        out.push_str(&rest[..at]);
        match next.next() {
            Some(value) => {
                use std::fmt::Write;
                write!(out, "{value}").expect("writing to a String");
            }
            // A hole without a value stays as it is: a wrong string must not take the
            // window down.
            None => out.push_str("{}"),
        }
        rest = &rest[at + 2..];
    }
    out.push_str(rest);
    out
}

/// Fills the `{name}` holes of `key`'s text; a hole without a value is left alone.
pub fn fill_named(lang: Lang, key: Key, args: &[(&str, &dyn std::fmt::Display)]) -> String {
    let mut out = text(lang, key).to_owned();
    for (name, value) in args {
        out = out.replace(&format!("{{{name}}}"), &value.to_string());
    }
    out
}

/// A nonnegative latency with a localized decimal separator. A small positive
/// measurement must not read as zero. The caller supplies the unit.
pub fn milliseconds(lang: Lang, ms: f64) -> impl std::fmt::Display {
    struct Value(Lang, f64);
    impl std::fmt::Display for Value {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            let separator = if self.0 == Lang::Ru { ',' } else { '.' };
            if self.1 > 0. && self.1 < 0.1 {
                return write!(f, "<0{separator}1");
            }
            let tenths = (self.1 * 10.).round() as u64;
            write!(f, "{}", tenths / 10)?;
            if !tenths.is_multiple_of(10) {
                write!(f, "{separator}{}", tenths % 10)?;
            }
            Ok(())
        }
    }
    Value(lang, ms)
}

/// A compact binary clipboard size, with at most one fractional digit.
pub fn clipboard_size(lang: Lang, bytes: u64) -> String {
    let (unit, key) = if bytes >= 1_048_576 {
        (1_048_576, Key::MebibytesAbbreviation)
    } else if bytes >= 1024 {
        (1024, Key::KibibytesAbbreviation)
    } else {
        (1, Key::BytesAbbreviation)
    };
    let whole = bytes / unit;
    let fraction = (bytes % unit) * 10 / unit;
    let suffix = text(lang, key);
    if fraction == 0 {
        format!("{whole} {suffix}")
    } else {
        let separator = if lang == Lang::Ru { ',' } else { '.' };
        format!("{whole}{separator}{fraction} {suffix}")
    }
}
/// Which form of a count a language puts after the number.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Form {
    /// 1, 21, 101: «1 минуту», «21 минуту».
    One,
    /// 2–4, 22–24: «2 минуты».
    Few,
    /// 5–20, 25–30, 11–14: «5 минут».
    Many,
}

/// The form `lang` uses for `n` whole things: Russian keeps three, English two (`one` below the
/// count of two, `many` above it, so «1 computer» and «2 computers»).
fn plural_form(lang: Lang, n: u64) -> Form {
    match lang {
        Lang::Ru => match n % 100 {
            11..=14 => Form::Many,
            _ => match n % 10 {
                1 => Form::One,
                2..=4 => Form::Few,
                _ => Form::Many,
            },
        },
        Lang::En => {
            if n == 1 {
                Form::One
            } else {
                Form::Many
            }
        }
    }
}

/// `1 computer`, `2 computers`, `5 computers`: the count with its noun.
pub fn computers(lang: Lang, n: u64) -> String {
    let noun = match plural_form(lang, n) {
        Form::One => text(lang, Key::Computer),
        Form::Few => text(lang, Key::ComputersFew),
        Form::Many => text(lang, Key::ComputersMany),
    };
    format!("{n} {noun}")
}

/// `1 display`, `2 displays`: the count with its noun.
pub fn displays(lang: Lang, n: u64) -> String {
    let noun = match plural_form(lang, n) {
        Form::One => text(lang, Key::Display),
        Form::Few => text(lang, Key::DisplaysFew),
        Form::Many => text(lang, Key::DisplaysMany),
    };
    format!("{n} {noun}")
}

/// Seconds in a minute.
const MINUTE: u64 = 60;
/// Seconds in an hour.
const HOUR: u64 = 60 * MINUTE;
/// Seconds in a day.
const DAY: u64 = 24 * HOUR;

/// The count with its number, in the phrase the language uses for it: `forms` are the one, few
/// and many phrases of the unit, in the order of [`Form`], each with an `{n}` hole.
fn counted(lang: Lang, n: u64, forms: [Key; 3]) -> String {
    let key = match plural_form(lang, n) {
        Form::One => forms[0],
        Form::Few => forms[1],
        Form::Many => forms[2],
    };
    fill_named(lang, key, &[("n", &n)])
}

/// How long ago a moment was: «только что», «10 минут назад», «час назад», «вчера», «4 дня назад».
///
/// The age is counted down to whole minutes, so the same answer is right for a whole minute and
/// nothing has to be redrawn every second: [`ago_next_change_in`] says when the next one is due.
/// The last minute, hour and day have phrases of their own, because both languages say
/// «минуту назад» and `a minute ago` rather than counting to one.
pub fn ago(lang: Lang, secs: u64) -> String {
    if secs < MINUTE {
        text(lang, Key::JustNow).to_owned()
    } else if secs < HOUR {
        match secs / MINUTE {
            1 => text(lang, Key::AMinuteAgo).to_owned(),
            minutes => counted(
                lang,
                minutes,
                [Key::MinutesAgoOne, Key::MinutesAgoFew, Key::MinutesAgoMany],
            ),
        }
    } else if secs < DAY {
        match secs / HOUR {
            1 => text(lang, Key::AnHourAgo).to_owned(),
            hours => counted(
                lang,
                hours,
                [Key::HoursAgoOne, Key::HoursAgoFew, Key::HoursAgoMany],
            ),
        }
    } else {
        match secs / DAY {
            1 => text(lang, Key::Yesterday).to_owned(),
            days => counted(
                lang,
                days,
                [Key::DaysAgoOne, Key::DaysAgoFew, Key::DaysAgoMany],
            ),
        }
    }
}

/// How many seconds [`ago`] keeps giving the same answer for an age of `secs` seconds: the
/// window asks for its next frame then instead of redrawing once a second.
///
/// A label only changes at a whole minute below an hour, at a whole hour below a day and at a
/// whole day after that, which is what the age is rounded down to. The answer is never zero:
/// the age is counted in whole seconds, so a minute that has just come round is the next one.
pub fn ago_next_change_in(secs: u64) -> u64 {
    if secs < MINUTE {
        MINUTE - secs
    } else if secs < HOUR {
        MINUTE - secs % MINUTE
    } else if secs < DAY {
        HOUR - secs % HOUR
    } else {
        DAY - secs % DAY
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clipboard_sizes_are_compact_and_localized() {
        assert_eq!(clipboard_size(Lang::Ru, 86), "86 Б");
        assert_eq!(clipboard_size(Lang::En, 86), "86 B");
        assert_eq!(clipboard_size(Lang::Ru, 1_048_576), "1 МиБ");
        assert_eq!(clipboard_size(Lang::En, 1_048_576), "1 MiB");
        assert_eq!(clipboard_size(Lang::Ru, 1536), "1,5 КиБ");
        assert_eq!(clipboard_size(Lang::En, 1536), "1.5 KiB");
        assert_eq!(clipboard_size(Lang::En, 0), "0 B");
    }

    #[test]
    fn no_translation_is_empty_and_the_english_one_has_no_cyrillic() {
        for &key in EVERY {
            for lang in [Lang::Ru, Lang::En] {
                let line = text(lang, key);
                assert!(!line.trim().is_empty(), "{key:?} in {lang:?}");
            }
            assert!(
                !text(Lang::En, key)
                    .chars()
                    .any(|c| ('\u{0400}'..='\u{04FF}').contains(&c)),
                "{key:?} is not translated"
            );
        }
    }

    #[test]
    fn the_plural_helpers_count_in_both_languages() {
        assert_eq!(computers(Lang::Ru, 1), "1 компьютер");
        assert_eq!(computers(Lang::Ru, 3), "3 компьютера");
        assert_eq!(computers(Lang::Ru, 11), "11 компьютеров");
        assert_eq!(computers(Lang::En, 1), "1 computer");
        assert_eq!(computers(Lang::En, 3), "3 computers");
        assert_eq!(displays(Lang::Ru, 2), "2 экрана");
        assert_eq!(displays(Lang::En, 2), "2 displays");
    }

    /// Every edge of the Russian rule: the teens take the many form however they end, and the
    /// hundreds do not hide the last digit.
    #[test]
    fn the_plural_form_matches_the_grammar_of_both_languages() {
        use Form::{Few, Many, One};
        let ru = |n| plural_form(Lang::Ru, n);
        assert_eq!(ru(1), One);
        assert_eq!(ru(2), Few);
        assert_eq!(ru(4), Few);
        assert_eq!(ru(5), Many);
        assert_eq!(ru(11), Many);
        assert_eq!(ru(12), Many);
        assert_eq!(ru(14), Many);
        assert_eq!(ru(21), One);
        assert_eq!(ru(22), Few);
        assert_eq!(ru(25), Many);
        assert_eq!(ru(101), One);
        assert_eq!(ru(102), Few);
        assert_eq!(ru(111), Many);
        assert_eq!(ru(114), Many);
        assert_eq!(ru(121), One);
        let en = |n| plural_form(Lang::En, n);
        assert_eq!(en(1), One);
        assert_eq!(en(2), Many);
        assert_eq!(en(11), Many);
        assert_eq!(en(21), Many);
        assert_eq!(en(111), Many);
    }

    /// The labels the owner asked for, at every boundary of the three units.
    #[test]
    fn ages_read_as_human_time_in_both_languages() {
        assert_eq!(ago(Lang::Ru, 0), "только что");
        assert_eq!(ago(Lang::Ru, 9), "только что");
        assert_eq!(ago(Lang::Ru, 59), "только что");
        assert_eq!(ago(Lang::Ru, 60), "минуту назад");
        assert_eq!(ago(Lang::Ru, 119), "минуту назад");
        assert_eq!(ago(Lang::Ru, 120), "2 минуты назад");
        assert_eq!(ago(Lang::Ru, 4 * 60), "4 минуты назад");
        assert_eq!(ago(Lang::Ru, 5 * 60), "5 минут назад");
        assert_eq!(ago(Lang::Ru, 656), "10 минут назад");
        assert_eq!(ago(Lang::Ru, 11 * 60), "11 минут назад");
        assert_eq!(ago(Lang::Ru, 21 * 60), "21 минуту назад");
        assert_eq!(ago(Lang::Ru, 22 * 60), "22 минуты назад");
        assert_eq!(ago(Lang::Ru, 59 * 60 + 59), "59 минут назад");
        assert_eq!(ago(Lang::Ru, HOUR), "час назад");
        assert_eq!(ago(Lang::Ru, HOUR + 59), "час назад");
        assert_eq!(ago(Lang::Ru, 2 * HOUR), "2 часа назад");
        assert_eq!(ago(Lang::Ru, 5 * HOUR), "5 часов назад");
        assert_eq!(ago(Lang::Ru, 11 * HOUR), "11 часов назад");
        assert_eq!(ago(Lang::Ru, 21 * HOUR), "21 час назад");
        assert_eq!(ago(Lang::Ru, 22 * HOUR), "22 часа назад");
        assert_eq!(ago(Lang::Ru, DAY - 1), "23 часа назад");
        assert_eq!(ago(Lang::Ru, DAY), "вчера");
        assert_eq!(ago(Lang::Ru, DAY + 11 * HOUR), "вчера");
        assert_eq!(ago(Lang::Ru, 2 * DAY), "2 дня назад");
        assert_eq!(ago(Lang::Ru, 5 * DAY), "5 дней назад");
        assert_eq!(ago(Lang::Ru, 11 * DAY), "11 дней назад");
        assert_eq!(ago(Lang::Ru, 21 * DAY), "21 день назад");
        assert_eq!(ago(Lang::Ru, 22 * DAY), "22 дня назад");
        assert_eq!(ago(Lang::Ru, 111 * DAY), "111 дней назад");

        assert_eq!(ago(Lang::En, 0), "just now");
        assert_eq!(ago(Lang::En, 59), "just now");
        assert_eq!(ago(Lang::En, 60), "a minute ago");
        assert_eq!(ago(Lang::En, 119), "a minute ago");
        assert_eq!(ago(Lang::En, 120), "2 minutes ago");
        assert_eq!(ago(Lang::En, 21 * 60), "21 minutes ago");
        assert_eq!(ago(Lang::En, HOUR), "an hour ago");
        assert_eq!(ago(Lang::En, 2 * HOUR), "2 hours ago");
        assert_eq!(ago(Lang::En, 3 * HOUR), "3 hours ago");
        assert_eq!(ago(Lang::En, DAY - 1), "23 hours ago");
        assert_eq!(ago(Lang::En, DAY), "yesterday");
        assert_eq!(ago(Lang::En, DAY + 5 * HOUR), "yesterday");
        assert_eq!(ago(Lang::En, 2 * DAY), "2 days ago");
        assert_eq!(ago(Lang::En, 4 * DAY), "4 days ago");
        assert_eq!(ago(Lang::En, 21 * DAY), "21 days ago");
    }

    /// The window redraws when the next label is due and not before: over four days, the answer
    /// this gives is exactly the moment [`ago`] starts saying something else.
    #[test]
    fn a_label_is_replaced_exactly_when_the_next_change_says() {
        for secs in 0..(4 * DAY + HOUR) {
            let next = ago_next_change_in(secs);
            assert!(next > 0, "no wait at {secs}s");
            for lang in [Lang::Ru, Lang::En] {
                assert_ne!(
                    ago(lang, secs),
                    ago(lang, secs + next),
                    "{lang:?} at {secs}s, next in {next}s"
                );
                assert_eq!(
                    ago(lang, secs),
                    ago(lang, secs + next - 1),
                    "{lang:?} at {secs}s, next in {next}s"
                );
            }
        }
    }

    #[test]
    fn the_placeholders_of_both_languages_are_the_same() {
        fn holes(text: &str) -> Vec<&str> {
            text.split('{')
                .skip(1)
                .filter_map(|part| part.split('}').next())
                .collect()
        }
        for &key in EVERY {
            assert_eq!(
                holes(text(Lang::Ru, key)),
                holes(text(Lang::En, key)),
                "{key:?}"
            );
        }
    }
}
