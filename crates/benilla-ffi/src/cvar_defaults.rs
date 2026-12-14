//! The reference's registered CVars, as `(name, default)`, for the VM this crate
//! loads the stock interface into: `GetCVar`, `SetCVar` and `GetCVarDefault` raise
//! `Couldn't find CVar named '%s'` (`0x842310`) on a name the table lacks, and the stock
//! FrameXML reads these by name at load (`statusBarText` in `TextStatusBar.lua:47`,
//! `useUiScale` in `WorldStateFrame.xml`).
//!
//! Mirrors `crates/benilla-app/src/cvars/table.rs` + `inert.rs` (the register sites are
//! `reference/cvars.tsv`): this crate links `benilla-ui`, not the app. Regenerate rather
//! than hand-edit; defaults are zhCN's where a row varies by locale.

/// Every host-backed row, then the reference's other script-visible ones.
pub(crate) const DEFAULTS: &[(&str, &str)] = &[
    ("realmName", ""),
    ("realmList", "127.0.0.1:3725"),
    ("autoClearAFK", "1"),
    ("MasterVolume", "1"),
    ("SoundVolume", "1"),
    ("MusicVolume", "0.4"),
    ("AmbienceVolume", "0.6"),
    ("MasterSoundEffects", "1"),
    ("EnableMusic", "1"),
    ("EnableAmbience", "1"),
    ("EnableErrorSpeech", "1"),
    ("Sound_EnableSoundWhenGameIsInBG", "0"),
    ("SoundReverb", "0"),
    ("SoundBufferSize", "100"),
    ("SoundOutputLimiter", "1"),
    ("uiScale", "0.9"),
    ("useUiScale", "0"),
    ("farclip", "350"),
    ("nearclip", "0.1"),
    ("deselectOnClick", "1"),
    // Deviation: the reference registers "1" only on koKR and "0" elsewhere
    // (`0x603368`-`0x603376`); this lane ships the walk-up on every locale, so one
    // right-click on a distant NPC is a walk instead of a refusal. The stock Controls
    // checkbox still turns it off.
    ("AutoInteract", "1"),
    ("BlockTrades", "0"),
    ("autoSelfCast", "0"),
    ("cameraView", "1"),
    ("cameraDistance", "0.0"),
    ("cameraPitch", "0.0"),
    ("cameraYaw", "0.0"),
    ("cameraDistanceA", "5.55"),
    ("cameraPitchA", "10.0"),
    ("cameraYawA", "0.0"),
    ("cameraDistanceB", "5.55"),
    ("cameraPitchB", "20.0"),
    ("cameraYawB", "0.0"),
    ("cameraDistanceC", "13.88"),
    ("cameraPitchC", "30.0"),
    ("cameraYawC", "0.0"),
    ("cameraDistanceD", "13.88"),
    ("cameraPitchD", "10.0"),
    ("cameraYawD", "0.0"),
    ("mouseInvertPitch", "0"),
    ("autoLootDefault", "0"),
    ("UnitNamePlayer", "1"),
    ("UnitNameNPC", "0"),
    ("UnitNameOwn", "0"),
    ("UnitNamePlayerGuild", "1"),
    ("UnitNamePlayerPVPTitle", "1"),
    ("WorldDetail", "1"),
    ("SmallCull", "0.04"),
    ("frillDensity", "32"),
    ("CombatLogRangeParty", "50"),
    ("CombatLogRangePartyPet", "50"),
    ("CombatLogRangeFriendlyPlayers", "50"),
    ("CombatLogRangeFriendlyPlayersPets", "50"),
    ("CombatLogRangeHostilePlayers", "50"),
    ("CombatLogRangeHostilePlayersPets", "50"),
    ("CombatLogRangeCreature", "30"),
    ("CombatDeathLogRange", "60"),
    ("CombatDamage", "1"),
    ("PetMeleeDamage", "1"),
    ("PetSpellDamage", "1"),
    ("CombatLogPeriodicSpells", "1"),
    ("SoundListenerAtCharacter", "1"),
    ("EmoteSounds", "1"),
    ("SoundZoneMusicNoDelay", "0"),
    ("assistAttack", "0"),
    ("cameraYawMoveSpeed", "180"),
    ("cameraPitchMoveSpeed", "90"),
    ("mousespeed", "1"),
    ("cameraDistanceMax", "15.0"),
    ("cameraDistanceMaxFactor", "1"),
    ("cameraSmoothStyle", "1"),
    ("cameraSmoothTrackingStyle", "1"),
    ("cameraYawSmoothSpeed", "180"),
    ("cameraPitchSmoothSpeed", "45.0"),
    ("cameraPivot", "1"),
    ("cameraPivotDXMax", "0.05"),
    ("cameraPivotDYMin", "0"),
    ("cameraTargetSmoothSpeed", "90"),
    ("cameraWaterCollision", "1"),
    ("cameraTerrainTilt", "0"),
    ("cameraGroundSmoothSpeed", "7.5"),
    ("cameraTerrainTiltTimeMin", "3"),
    ("cameraTerrainTiltTimeMax", "10"),
    ("cameraBobbing", "0"),
    ("cameraBobbingLRAmplitude", "2"),
    ("cameraBobbingUDAmplitude", "2"),
    ("cameraBobbingFrequency", "0.8"),
    ("cameraBobbingSmoothSpeed", "0.8"),
    ("statusBarText", "0"),
    ("UberTooltips", "1"),
    ("ChatBubbles", "1"),
    ("ChatBubblesParty", "0"),
    ("profanityFilter", "1"),
    ("spamFilter", "1"),
    ("gameTip", "0"),
    ("showGameTips", "1"),
    ("showLootSpam", "1"),
    ("guildMemberNotify", "0"),
    ("minimapZoom", "3"),
    ("minimapInsideZoom", "3"),
    ("checkAddonVersion", "1"),
    ("scriptMemory", "49152"),
    ("gxApi", ""),
    ("gxVSync", "1"),
    ("gxWindow", "1"),
    ("gxResolution", "1600x900"),
    ("boothHalfRate", "1"),
    ("gxMultisample", "1"),
    ("gxColorBits", "32"),
    ("gxDepthBits", "32"),
    ("trilinear", "1"),
    ("anisotropic", "1"),
    ("shadowLevel", "1"),
    ("doodadAnim", "1"),
    ("texLodBias", "0.0"),
    ("baseMip", "0"),
    ("spellEffectLevel", "2"),
    ("weatherDensity", "3"),
    ("gamma", "1.000000"),
    ("DesktopGamma", "0"),
    ("ffx", "1"),
    ("ffxGlow", "1"),
    ("ffxDeath", "1"),
    ("pixelShaders", "1"),
    ("specular", "1"),
    ("M2UseShaders", "1"),
    ("M2UsePixelShaders", "0"),
    ("lod", "1"),
    ("movieSubtitle", "0"),
    ("useWeatherShaders", "1"),
    ("gxMaximize", "1"),
    ("gxTripleBuffer", "0"),
    ("gxCursor", "1"),
    ("gxFixLag", "1"),
    ("gxRefresh", "75"),
    ("renderScale", "1"),
    ("fpsJournal", "0"),
    ("lastCharacterIndex", "0"),
    ("readTOS", "0"),
    ("readEULA", "0"),
    ("readScanning", "0"),
    ("readContest", "0"),
    ("cameraCustomViewSmoothing", "0"),
    ("cameraDistanceMoveSpeed", "8.33"),
    ("cameraDistanceSmoothSpeed", "8.33"),
    ("cameraDive", "1"),
    ("cameraFoVSmoothSpeed", "0.5"),
    ("cameraHeightIgnoreStandState", "0"),
    ("cameraHeightSmoothSpeed", "1.2"),
    ("cameraPitchSmoothMax", "30.0"),
    ("cameraPitchSmoothMin", "0.0"),
    ("cameraSmoothAlwaysFearDelay", "0.0"),
    ("cameraSmoothAlwaysFearFactor", "1.0"),
    ("cameraSmoothAlwaysIdleDelay", "0.0"),
    ("cameraSmoothAlwaysIdleFactor", "1.0"),
    ("cameraSmoothAlwaysMoveDelay", "0.0"),
    ("cameraSmoothAlwaysMoveFactor", "1.0"),
    ("cameraSmoothAlwaysStopDelay", "0.0"),
    ("cameraSmoothAlwaysStopFactor", "1.0"),
    ("cameraSmoothAlwaysStrafeDelay", "0.0"),
    ("cameraSmoothAlwaysStrafeFactor", "1.0"),
    ("cameraSmoothAlwaysTrackDelay", "0.0"),
    ("cameraSmoothAlwaysTrackFactor", "1.0"),
    ("cameraSmoothAlwaysTurnDelay", "0.0"),
    ("cameraSmoothAlwaysTurnFactor", "1.0"),
    ("cameraSmoothNeverFearDelay", "0.0"),
    ("cameraSmoothNeverFearFactor", "0.0"),
    ("cameraSmoothNeverIdleDelay", "0.0"),
    ("cameraSmoothNeverIdleFactor", "0.0"),
    ("cameraSmoothNeverMoveDelay", "0.0"),
    ("cameraSmoothNeverMoveFactor", "0.0"),
    ("cameraSmoothNeverStopDelay", "0.0"),
    ("cameraSmoothNeverStopFactor", "0.0"),
    ("cameraSmoothNeverStrafeDelay", "0.0"),
    ("cameraSmoothNeverStrafeFactor", "0.0"),
    ("cameraSmoothNeverTrackDelay", "0.0"),
    ("cameraSmoothNeverTrackFactor", "0.0"),
    ("cameraSmoothNeverTurnDelay", "0.0"),
    ("cameraSmoothNeverTurnFactor", "0.0"),
    ("cameraSmoothPitch", "0"),
    ("cameraSmoothSmartFearDelay", "0.4"),
    ("cameraSmoothSmartFearFactor", "10.0"),
    ("cameraSmoothSmartIdleDelay", "0.0"),
    ("cameraSmoothSmartIdleFactor", "0.0"),
    ("cameraSmoothSmartMoveDelay", "0.0"),
    ("cameraSmoothSmartMoveFactor", "1.0"),
    ("cameraSmoothSmartStopDelay", "0.0"),
    ("cameraSmoothSmartStopFactor", "0.0"),
    ("cameraSmoothSmartStrafeDelay", "0.0"),
    ("cameraSmoothSmartStrafeFactor", "1.0"),
    ("cameraSmoothSmartTrackDelay", "0.4"),
    ("cameraSmoothSmartTrackFactor", "10.0"),
    ("cameraSmoothSmartTurnDelay", "0.0"),
    ("cameraSmoothSmartTurnFactor", "1.0"),
    ("cameraSmoothTimeMax", "2.0"),
    ("cameraSmoothTimeMin", "0.1"),
    ("cameraSmoothViewDataAlwaysDistanceDelay", "0.0"),
    ("cameraSmoothViewDataAlwaysDistanceFactor", "0.0"),
    ("cameraSmoothViewDataAlwaysPitchDelay", "0.0"),
    ("cameraSmoothViewDataAlwaysPitchFactor", "0.0"),
    ("cameraSmoothViewDataAlwaysYawDelay", "0.0"),
    ("cameraSmoothViewDataAlwaysYawFactor", "1.0"),
    ("cameraSmoothViewDataNeverDistanceDelay", "0.0"),
    ("cameraSmoothViewDataNeverDistanceFactor", "0.0"),
    ("cameraSmoothViewDataNeverPitchDelay", "0.0"),
    ("cameraSmoothViewDataNeverPitchFactor", "0.0"),
    ("cameraSmoothViewDataNeverYawDelay", "0.0"),
    ("cameraSmoothViewDataNeverYawFactor", "0.0"),
    ("cameraSmoothViewDataSmartDistanceDelay", "0.0"),
    ("cameraSmoothViewDataSmartDistanceFactor", "0.0"),
    ("cameraSmoothViewDataSmartPitchDelay", "0.0"),
    ("cameraSmoothViewDataSmartPitchFactor", "1.0"),
    ("cameraSmoothViewDataSmartYawDelay", "0.0"),
    ("cameraSmoothViewDataSmartYawFactor", "1.0"),
    ("cameraSmoothYaw", "1"),
    ("cameraSubmergeFinalPitch", "5.0"),
    ("cameraSubmergePitch", "18.0"),
    ("cameraSurfaceFinalPitch", "5.0"),
    ("cameraSurfacePitch", "0.0"),
    ("cameraTerrainTiltAlwaysFallAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysFallDelay", "0.0"),
    ("cameraTerrainTiltAlwaysFallFactor", "0.75"),
    ("cameraTerrainTiltAlwaysFearAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysFearDelay", "0.0"),
    ("cameraTerrainTiltAlwaysFearFactor", "1.0"),
    ("cameraTerrainTiltAlwaysIdleAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysIdleDelay", "0.0"),
    ("cameraTerrainTiltAlwaysIdleFactor", "1.0"),
    ("cameraTerrainTiltAlwaysJumpAbsorb", "0.0"),
    ("cameraTerrainTiltAlwaysJumpDelay", "0.0"),
    ("cameraTerrainTiltAlwaysJumpFactor", "-1.0"),
    ("cameraTerrainTiltAlwaysMoveAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysMoveDelay", "0.0"),
    ("cameraTerrainTiltAlwaysMoveFactor", "1.0"),
    ("cameraTerrainTiltAlwaysStrafeAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysStrafeDelay", "0.0"),
    ("cameraTerrainTiltAlwaysStrafeFactor", "1.0"),
    ("cameraTerrainTiltAlwaysSwimAbsorb", "0.0"),
    ("cameraTerrainTiltAlwaysSwimDelay", "0.0"),
    ("cameraTerrainTiltAlwaysSwimFactor", "1.0"),
    ("cameraTerrainTiltAlwaysTaxiAbsorb", "0.0"),
    ("cameraTerrainTiltAlwaysTaxiDelay", "0.0"),
    ("cameraTerrainTiltAlwaysTaxiFactor", "1.0"),
    ("cameraTerrainTiltAlwaysTrackAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysTrackDelay", "0.0"),
    ("cameraTerrainTiltAlwaysTrackFactor", "1.0"),
    ("cameraTerrainTiltAlwaysTurnAbsorb", "1.0"),
    ("cameraTerrainTiltAlwaysTurnDelay", "0.0"),
    ("cameraTerrainTiltAlwaysTurnFactor", "1.0"),
    ("cameraTerrainTiltNeverFallAbsorb", "0.0"),
    ("cameraTerrainTiltNeverFallDelay", "0.0"),
    ("cameraTerrainTiltNeverFallFactor", "-1.0"),
    ("cameraTerrainTiltNeverFearAbsorb", "0.0"),
    ("cameraTerrainTiltNeverFearDelay", "0.0"),
    ("cameraTerrainTiltNeverFearFactor", "-1.0"),
    ("cameraTerrainTiltNeverIdleAbsorb", "0.0"),
    ("cameraTerrainTiltNeverIdleDelay", "0.0"),
    ("cameraTerrainTiltNeverIdleFactor", "-1.0"),
    ("cameraTerrainTiltNeverJumpAbsorb", "0.0"),
    ("cameraTerrainTiltNeverJumpDelay", "0.0"),
    ("cameraTerrainTiltNeverJumpFactor", "-1.0"),
    ("cameraTerrainTiltNeverMoveAbsorb", "0.0"),
    ("cameraTerrainTiltNeverMoveDelay", "0.0"),
    ("cameraTerrainTiltNeverMoveFactor", "-1.0"),
    ("cameraTerrainTiltNeverStrafeAbsorb", "0.0"),
    ("cameraTerrainTiltNeverStrafeDelay", "0.0"),
    ("cameraTerrainTiltNeverStrafeFactor", "-1.0"),
    ("cameraTerrainTiltNeverSwimAbsorb", "0.0"),
    ("cameraTerrainTiltNeverSwimDelay", "0.0"),
    ("cameraTerrainTiltNeverSwimFactor", "-1.0"),
    ("cameraTerrainTiltNeverTaxiAbsorb", "0.0"),
    ("cameraTerrainTiltNeverTaxiDelay", "0.0"),
    ("cameraTerrainTiltNeverTaxiFactor", "-1.0"),
    ("cameraTerrainTiltNeverTrackAbsorb", "0.0"),
    ("cameraTerrainTiltNeverTrackDelay", "0.0"),
    ("cameraTerrainTiltNeverTrackFactor", "-1.0"),
    ("cameraTerrainTiltNeverTurnAbsorb", "0.0"),
    ("cameraTerrainTiltNeverTurnDelay", "0.0"),
    ("cameraTerrainTiltNeverTurnFactor", "-1.0"),
    ("cameraTerrainTiltSmartFallAbsorb", "1.0"),
    ("cameraTerrainTiltSmartFallDelay", "0.0"),
    ("cameraTerrainTiltSmartFallFactor", "0.75"),
    ("cameraTerrainTiltSmartFearAbsorb", "1.0"),
    ("cameraTerrainTiltSmartFearDelay", "0.0"),
    ("cameraTerrainTiltSmartFearFactor", "1.0"),
    ("cameraTerrainTiltSmartIdleAbsorb", "0.0"),
    ("cameraTerrainTiltSmartIdleDelay", "0.0"),
    ("cameraTerrainTiltSmartIdleFactor", "-1.0"),
    ("cameraTerrainTiltSmartJumpAbsorb", "0.0"),
    ("cameraTerrainTiltSmartJumpDelay", "0.0"),
    ("cameraTerrainTiltSmartJumpFactor", "-1.0"),
    ("cameraTerrainTiltSmartMoveAbsorb", "1.0"),
    ("cameraTerrainTiltSmartMoveDelay", "0.0"),
    ("cameraTerrainTiltSmartMoveFactor", "1.0"),
    ("cameraTerrainTiltSmartStrafeAbsorb", "1.0"),
    ("cameraTerrainTiltSmartStrafeDelay", "0.0"),
    ("cameraTerrainTiltSmartStrafeFactor", "1.0"),
    ("cameraTerrainTiltSmartSwimAbsorb", "0.0"),
    ("cameraTerrainTiltSmartSwimDelay", "0.0"),
    ("cameraTerrainTiltSmartSwimFactor", "1.0"),
    ("cameraTerrainTiltSmartTaxiAbsorb", "0.0"),
    ("cameraTerrainTiltSmartTaxiDelay", "0.0"),
    ("cameraTerrainTiltSmartTaxiFactor", "1.0"),
    ("cameraTerrainTiltSmartTrackAbsorb", "1.0"),
    ("cameraTerrainTiltSmartTrackDelay", "0.0"),
    ("cameraTerrainTiltSmartTrackFactor", "1.0"),
    ("cameraTerrainTiltSmartTurnAbsorb", "1.0"),
    ("cameraTerrainTiltSmartTurnDelay", "0.0"),
    ("cameraTerrainTiltSmartTurnFactor", "1.0"),
    ("cameraViewBlendStyle", "1"),
    ("cameraYawSmoothMax", "0.0"),
    ("cameraYawSmoothMin", "0.0"),
    ("camerasmooth", "1"),
    ("SoundDriver", "-1"),
    ("SoundInitFlags", "128"),
    ("SoundMaxHardwareChannels", "12"),
    ("SoundMemoryCache", "4"),
    ("SoundMinHardwareChannels", "-1"),
    ("SoundMixRate", "44100"),
    ("SoundMixer", "-1"),
    ("SoundOutputSystem", "-1"),
    ("SoundRolloffFactor", "4"),
    ("SoundSoftwareChannels", "12"),
    ("accountName", ""),
    ("automoveturnspeednarrow", "800"),
    ("automoveturnspeedwide", "1200"),
    ("bspcache", "1"),
    ("combatLogOn", "1"),
    ("CombatModeMaxDistance", "30.0f"),
    ("debugTaint", "0"),
    ("disableOptionalSpeech", "0"),
    ("DistCull", "500"),
    ("EnableGroupSpeech", "1"),
    ("ErrorFilter", "all"),
    ("ErrorLevelMax", "3"),
    ("ErrorLevelMin", "1"),
    ("Errors", "0"),
    ("ffxRectangle", "1"),
    ("footstepBias", "0.125"),
    ("FootstepSounds", "1"),
    ("fullAlpha", "0"),
    ("gxAspect", "1"),
    ("gxMultisampleQuality", "0.0"),
    ("gxOverride", ""),
    ("horizonfarclip", "2112"),
    ("hwDetect", "1"),
    ("Joystick", "0"),
    ("lodDist", "100.0"),
    ("M2BatchDoodads", "1"),
    ("M2Faster", "1"),
    ("M2FasterDebug", "0"),
    ("M2UseClipPlanes", "1"),
    ("M2UseThreads", "1"),
    ("M2UseZFill", "1"),
    ("mapObjLightLOD", "0"),
    ("mapObjOverbright", "1"),
    ("mapShadows", "1"),
    ("MapWaterSounds", "1"),
    ("MaxLights", "4"),
    ("mouseInvertYaw", "0"),
    ("movie", "1"),
    ("ObjectSelectionCircle", "1"),
    ("occlusion", "1"),
    ("particleDensity", "1.0"),
    ("PlayerAnim", "0"),
    ("PlayerFadeInRate", "4096"),
    ("PlayerFadeOutAlpha", "128"),
    ("PlayerFadeOutRate", "4096"),
    ("shadowBias", "0.1"),
    ("shadowLOD", "1"),
    ("ShowErrors", "1"),
    ("showfootprintparticles", "1"),
    ("showfootprints", "1"),
    ("showsmartrects", "0"),
    ("SkyCloudLOD", "0"),
    ("TargetAnim", "0"),
    ("targetNearestDistance", "41.000000"),
    ("targetNearestDistanceRadius", "10.000000"),
    ("textureLodDist", "777.0"),
    ("timingModeOverride", "0"),
    ("triangleStrips", "1"),
    ("unitDrawDist", "300.0"),
    ("UnitNameRenderMode", "2"),
    ("violenceLevel", "2"),
    ("waterLOD", "0"),
    ("widescreen", "1"),
];

/// The rows the VM starts from, ahead of [`DEFAULTS`]: `config.toml`'s own, and — where it names no
/// realm — the install's `realmlist.wtf`, which the reference reads into the same CVar
/// (`0x5ab680` → `0x63d820`). With neither on the drive, the registered default stands.
pub(crate) fn saved_base(data_dir: &str) -> Vec<(String, String)> {
    with_realmlist_wtf(benilla_app::stored_cvars(), std::path::Path::new(data_dir))
}

/// `rows`, plus the `realmlist.wtf` address when no row names `realmList`: a row the player keeps in
/// `config.toml` outlives the install's file, the file outlives the built-in default.
fn with_realmlist_wtf(
    mut rows: Vec<(String, String)>,
    data_dir: &std::path::Path,
) -> Vec<(String, String)> {
    if rows
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case(benilla_app::CVAR_REALMLIST))
    {
        return rows;
    }
    if let Some(address) = benilla_app::realmlist_wtf(data_dir) {
        rows.push((benilla_app::CVAR_REALMLIST.to_string(), address));
    }
    rows
}

#[cfg(test)]
mod tests {
    use super::*;
    use benilla_ui::script::UiScript;

    /// A temp install: the `Data` folder the host names, with the file beside it. One folder per
    /// call: these run on parallel threads and each writes or removes the same `realmlist.wtf`.
    fn install(address: Option<&str>) -> std::path::PathBuf {
        static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let root =
            std::env::temp_dir().join(format!("benilla-ffi-realmlist-{}-{n}", std::process::id()));
        let data = root.join("Data");
        std::fs::create_dir_all(&data).unwrap();
        match address {
            Some(address) => std::fs::write(
                root.join("realmlist.wtf"),
                format!("set realmlist {address}\r\n"),
            )
            .unwrap(),
            None => {
                let _ = std::fs::remove_file(root.join("realmlist.wtf"));
            }
        }
        data
    }

    /// The install's file is what a bare launch dials: it reaches the registered rows and the
    /// stock `GetCVar` answers from it, so no `127.0.0.1` stands between the drive and the socket.
    #[test]
    fn the_install_s_file_seeds_the_realm_the_vm_dials() {
        let data = install(Some("203.0.113.7:3725"));
        let rows = with_realmlist_wtf(Vec::new(), &data);
        let mut script = UiScript::new().unwrap();
        script.set_cvar_saved_base(rows);
        script.register_cvars(super::DEFAULTS.iter().copied());
        assert_eq!(
            script.cvar("realmList").as_deref(),
            Some("203.0.113.7:3725"),
            "realmlist.wtf never reached the CVar"
        );
        let _ = std::fs::remove_dir_all(data.parent().unwrap());
    }

    /// A row the player keeps in `config.toml` outranks the install's own file.
    #[test]
    fn a_saved_row_outranks_the_install_s_file() {
        let data = install(Some("203.0.113.7:3725"));
        let rows = with_realmlist_wtf(
            [("realmList".to_string(), "198.51.100.9:3725".to_string())].to_vec(),
            &data,
        );
        assert_eq!(
            rows.as_slice(),
            [("realmList".to_string(), "198.51.100.9:3725".to_string())].as_slice(),
            "the file overwrote the player's own address"
        );
        let _ = std::fs::remove_dir_all(data.parent().unwrap());
    }

    /// No file, no row: nothing is invented beyond the registered default.
    #[test]
    fn no_file_adds_no_row() {
        let data = install(None);
        assert!(with_realmlist_wtf(Vec::new(), &data).is_empty());
        let _ = std::fs::remove_dir_all(data.parent().unwrap());
    }

    /// A disk row is what the registered default gives way to: seeded before the rows, the
    /// `config.toml` value is what the stock `GetCVar` answers, so `realmList` off the drive is the
    /// address a logon dials when neither the command line nor `$WOW_HOST` names one.
    #[test]
    fn a_saved_row_beats_the_registered_default() {
        let mut script = UiScript::new().unwrap();
        script.set_cvar_saved_base([("realmList".to_string(), "203.0.113.7:3725".to_string())]);
        script.register_cvars(super::DEFAULTS.iter().copied());
        assert_eq!(
            script.cvar("realmList").as_deref(),
            Some("203.0.113.7:3725"),
            "the registered row ignored the saved base"
        );
    }

    /// With no saved base the row is the reference's own default, unchanged.
    #[test]
    fn with_no_saved_base_the_registered_default_stands() {
        let script = UiScript::new().unwrap();
        script.register_cvars(super::DEFAULTS.iter().copied());
        assert_eq!(script.cvar("realmList").as_deref(), Some("127.0.0.1:3725"));
    }
}
