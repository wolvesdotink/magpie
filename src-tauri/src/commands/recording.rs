//! Recording-control Tauri commands and their helpers.
//!
//! Four user-facing commands:
//!   - start_recording — opens the cpal stream, kicks off the streaming-
//!     preview worker (if enabled) and the amplitude emitter, registers
//!     Escape as a cancel shortcut.
//!   - stop_recording — closes the stream, runs the final transcription
//!     on a spawn_blocking task, applies postprocess + self-correction,
//!     pastes via the output module, kicks off correction detection.
//!   - toggle_recording — start-if-stopped / stop-if-running.
//!   - cancel_recording — Escape-bound; tears down without transcribing.
//!
//! Two private helpers (`register_escape_shortcut`, `unregister_escape_shortcut`)
//! manage the global Escape binding's lifetime so it only exists while a
//! recording is in flight.

use std::sync::Arc;

use tauri::{AppHandle, Manager, State};

use crate::audio;
use crate::command_error::CommandError;
use crate::correction;
use crate::correction_detector;
use crate::events::{
    self, event_names, AudioAmplitudePayload, TranscriptionError, TranscriptionResult,
};
use crate::frontmost_app;
use crate::output;
use crate::overlay;
use crate::resolver;
use crate::state::{lock_or_recover, AppState};
use crate::styles::CorrectionOverride;
use crate::transcription::backend::{
    CancellationToken, RecordingLanguages, TranscribeMode, TranscribeOptions,
};
use crate::transcription::postprocess;
use crate::transcription::streaming;
use crate::tray::{self, TrayState};

#[tauri::command]
pub async fn start_recording(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    if state.is_recording() {
        return Err(CommandError::InvalidArgument {
            message: "Already recording".into(),
        });
    }

    if state.is_processing() {
        return Err(CommandError::InvalidArgument {
            message: "Currently processing".into(),
        });
    }

    // Pre-flight the microphone TCC grant. cpal will otherwise open a stream
    // that delivers silent samples (or fails with an opaque device error,
    // depending on macOS version), and the user gets a transcription full
    // of nothing without knowing why. Returning a typed `PermissionDenied`
    // here lets the frontend dispatch to the "Grant microphone access" CTA.
    if crate::permissions::microphone_authorization_status()
        != crate::permissions::MicrophoneAuthStatus::Authorized
    {
        return Err(CommandError::PermissionDenied {
            permission: "microphone".into(),
        });
    }

    let state_arc = state.inner().clone();
    let languages = {
        let settings = lock_or_recover(&state.settings);
        RecordingLanguages {
            source: settings.language.clone(),
            target: settings.translation_language.clone(),
        }
    };
    *lock_or_recover(&state.recording_languages) = languages.clone();

    // Capture frontmost app BEFORE the audio stream opens so we can attribute
    // this recording's profile + vocabulary learning to wherever the user's
    // intent began (Magpie's own settings window does not steal focus during
    // start_recording, so this is the right moment).
    {
        let mut current_app = lock_or_recover(&state.current_recording_app);
        *current_app = frontmost_app::detect();
        if let Some(ref app) = *current_app {
            log::info!("Recording target: {} ({})", app.name, app.bundle_id);
        } else {
            log::debug!("No frontmost app detected at recording start");
        }
    }

    let (stream, sample_rate) = audio::capture::start_recording(&state_arc)?;

    {
        let mut sr = lock_or_recover(&state.capture_sample_rate);
        *sr = sample_rate;
    }
    {
        let mut active = lock_or_recover(&state.active_stream);
        *active = Some(stream);
    }

    state.set_recording(true);
    tray::set_tray_icon(&app, TrayState::Recording);
    tray::set_tray_status(&app, "Magpie — Recording...");
    overlay::show_overlay(&app);
    events::emit_event(&app, event_names::RECORDING_STARTED, ());

    // Mark activity so Memory Saver's idle clock won't unload mid-session.
    state.mark_activity();

    // Memory Saver: the model may be unloaded (or never eagerly loaded this
    // launch). Kick off a background load now so it's ready by the time the
    // user stops speaking — overlapping the load with dictation hides most of
    // the cold-start latency. No-op fast path when already resident; serialized
    // with the stop-time load and the idle-unload watchdog via model_load_lock.
    if lock_or_recover(&state.backend).is_none() {
        let preload_state = state_arc.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::model_loading::ensure_backend_loaded(&preload_state);
        });
    }

    // Same for the language model, which cleanup and translation both need
    // right after speech ends. For translation also evaluate the
    // instructions now, so the first caption doesn't wait for them.
    let self_correction = lock_or_recover(&state.settings).self_correction;
    if languages.target.is_some() || self_correction {
        let preload_state = state_arc.clone();
        let target = languages.target.clone();
        tauri::async_runtime::spawn_blocking(move || {
            crate::model_loading::ensure_correction_loaded(&preload_state);
            if let Some(target) = target {
                crate::model_loading::warm_up_translation(&preload_state, &target);
            }
        });
    }

    // Spawn the streaming-preview worker. It will poll the audio buffer
    // every ~300 ms and emit PARTIAL_TRANSCRIPTION events the overlay can
    // render as a live caption. It waits for a cold backend load. Skip if
    // the user has disabled the live
    // preview in Settings (default off; final-on-stop is unaffected).
    let streaming_enabled = lock_or_recover(&state.settings).streaming_preview;
    if streaming_enabled {
        let handle = streaming::spawn_streaming_worker(app.clone(), state_arc.clone());
        *lock_or_recover(&state.streaming_handle) = Some(handle);
    } else {
        log::info!("Streaming worker not started: live preview disabled in settings");
    }

    // Spawn the amplitude emitter on the tokio runtime so the wake-ups are
    // scheduled by the runtime rather than by `std::thread::sleep`. The task
    // exits naturally when `is_recording()` flips back to false.
    {
        let emitter_app = app.clone();
        let emitter_state = state_arc.clone();
        tauri::async_runtime::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_millis(50));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

            while emitter_state.is_recording() {
                ticker.tick().await;
                let rms = emitter_state.get_amplitude();

                // Scale and clamp: raw RMS from speech is typically 0.001–0.1.
                // Multiply by 8 and clamp to [0, 1] for a usable range.
                // Apply a mild power curve for better perceptual mapping.
                let scaled = (rms * 8.0).min(1.0);
                let normalized = scaled.powf(0.7);

                events::emit_event(
                    &emitter_app,
                    event_names::AUDIO_AMPLITUDE,
                    AudioAmplitudePayload {
                        amplitude: normalized,
                    },
                );
            }

            // Emit a final zero so the frontend can animate bars down to rest.
            events::emit_event(
                &emitter_app,
                event_names::AUDIO_AMPLITUDE,
                AudioAmplitudePayload { amplitude: 0.0 },
            );

            log::debug!("Amplitude emitter task exiting");
        });
    }

    log::info!("Recording started at {} Hz", sample_rate);

    // Bind Escape as a global cancel shortcut for the lifetime of this
    // recording. Torn down in stop_recording / cancel_recording. Best-effort:
    // a failure here (e.g. user's custom shortcut is also Escape) is logged
    // but does not block the recording from continuing.
    if let Err(e) = register_escape_shortcut(&app) {
        log::warn!("Could not register Escape cancel shortcut: {}", e);
    }

    Ok(())
}

#[tauri::command]
pub async fn stop_recording(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    if !state.is_recording() {
        return Err(CommandError::InvalidArgument {
            message: "Not recording".into(),
        });
    }

    // Mark activity so Memory Saver's idle clock counts from this dictation.
    state.mark_activity();

    // Drop the stream to stop recording
    {
        let mut active = lock_or_recover(&state.active_stream);
        *active = None;
    }

    state.set_recording(false);

    // Give immediate stop feedback and prevent another recording while the
    // preview worker is settling. Cancelled results are dropped before emit.
    state.set_processing(true);
    tray::set_tray_icon(&app, TrayState::Processing);
    tray::set_tray_status(&app, "Magpie — Transcribing...");
    unregister_escape_shortcut(&app);
    events::emit_event(&app, event_names::RECORDING_STOPPED, ());
    events::emit_event(&app, event_names::TRANSCRIPTION_STARTED, ());

    let streaming_handle = lock_or_recover(&state.streaming_handle).take();
    if let Some(h) = streaming_handle {
        h.partial_cancel.cancel();
        h.cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_millis(2000), h.join).await;
    }

    // Snapshot the audio under a brief lock, then clear so the next
    // recording starts clean. The ring buffer may have evicted older
    // samples if the user dictated past MAX_BUFFER_SAMPLES — the
    // snapshot reflects the retained window only.
    let audio_data = {
        let mut buffer = lock_or_recover(&state.audio_buffer);
        let data = buffer.snapshot();
        if buffer.has_overflowed() {
            log::warn!(
                "Audio ring buffer overflowed during this recording — \
                 final transcription is from the most recent {} samples only",
                data.len()
            );
        }
        buffer.clear();
        data
    };

    let sample_rate = *lock_or_recover(&state.capture_sample_rate);

    log::info!(
        "Recorded {} samples ({:.1}s) at {} Hz",
        audio_data.len(),
        audio_data.len() as f64 / sample_rate as f64,
        sample_rate
    );

    // Spawn transcription on a background thread
    let state_arc = state.inner().clone();
    let app_clone = app.clone();

    tokio::task::spawn_blocking(move || {
        // Tracks whether the transcription pipeline produced an error so the
        // overlay's auto-dismissing error pill has time to be seen by the
        // user before the overlay window hides itself.
        let mut had_error = false;

        // Get language setting (needed before resolver call, which doesn't
        // touch language).
        let languages = lock_or_recover(&state_arc.recording_languages).clone();
        let language = languages.source;
        let translation_language = languages.target;

        // Resolve effective configuration (profile match → style + vocab merge
        // + compiled custom rules + correction override).
        let effective = match resolver::resolve(
            &state_arc.current_recording_app,
            &state_arc.profiles,
            &state_arc.styles,
            &state_arc.vocabulary,
            &state_arc.settings,
        ) {
            Ok(e) => e,
            Err(e) => {
                log::error!("Effective resolution failed: {}", e);
                events::emit_event(
                    &app_clone,
                    event_names::TRANSCRIPTION_ERROR,
                    TranscriptionError {
                        error: format!("Style configuration error: {}", e),
                    },
                );
                state_arc.set_processing(false);
                tray::set_tray_icon(&app_clone, TrayState::Idle);
                tray::set_tray_status(&app_clone, "Magpie — Ready");
                overlay::hide_overlay(&app_clone);
                return;
            }
        };

        let initial_prompt = effective.initial_prompt;
        let vocab_replacements = effective.vocab_replacements;
        let formatting = effective.formatting;
        let compiled_transforms = effective.compiled_transforms;
        let correction_override = effective.correction;
        let resolved_remove_fillers = effective.remove_fillers;
        let vocab_learning_enabled = effective.vocab_learning_enabled;
        let writing_samples = effective.writing_samples;

        let prompt_ref = if initial_prompt.is_empty() {
            None
        } else {
            Some(initial_prompt.as_str())
        };

        // Clone the backend Arc out under a brief lock and release before
        // running inference. A model swap that lands after this clone
        // returns will not affect this call — the old Arc keeps the old
        // backend alive until this scope ends. Named `asr_backend` to avoid
        // shadowing inside the correction block below, which has its own
        // `backend` (the LlamaBackend).
        let asr_backend = {
            let resident = lock_or_recover(&state_arc.backend).clone();
            if resident.is_some() {
                resident
            } else {
                // Memory Saver (or first dictation this launch): the model
                // isn't resident. Load it now — we're on a blocking task, so
                // a synchronous load is fine. Flag the overlay so it shows
                // "Preparing model" instead of a stuck "Transcribing".
                events::emit_event(
                    &app_clone,
                    event_names::MODEL_LOADING,
                    crate::events::ModelLoadingPayload { loading: true },
                );
                let loaded = crate::model_loading::ensure_backend_loaded(&state_arc);
                events::emit_event(
                    &app_clone,
                    event_names::MODEL_LOADING,
                    crate::events::ModelLoadingPayload { loading: false },
                );
                loaded
            }
        };
        if let Some(asr_backend) = asr_backend {
            // Resample to whatever rate the backend wants (16kHz for whisper.cpp).
            let target_rate = asr_backend.capabilities().sample_rate_hz;
            let resampled = audio::resample::resample(&audio_data, sample_rate, target_rate);

            let cancel = CancellationToken::new(); // unused for Final today; reserved
            let opts = TranscribeOptions {
                language: language.as_deref(),
                initial_prompt: prompt_ref,
                mode: TranscribeMode::Final,
            };
            let transcribe_result = asr_backend.transcribe(&resampled, &opts, &cancel);
            match transcribe_result {
                Ok(out) => {
                    let raw_text = out.text;
                    let duration_ms = out.duration_ms;
                    // Speech that is already in the target language needs no
                    // translation pass. Dropping the target here also gives
                    // it the normal formatting and vocabulary learning.
                    let translation_language = translation_language
                        .filter(|target| out.language.as_deref() != Some(target.as_str()));
                    // Post-process with style-resolved formatting + custom rules.
                    let filler_words = {
                        let settings = lock_or_recover(&state_arc.settings);
                        postprocess::fillers_for_language(
                            &settings.filler_words,
                            out.language.as_deref(),
                        )
                    };

                    let source_formatting = if translation_language.is_some() {
                        crate::styles::FormattingRules {
                            casing: crate::styles::CasingMode::Preserve,
                            collapse_whitespace: false,
                            ..Default::default()
                        }
                    } else {
                        formatting.clone()
                    };
                    let text = postprocess::postprocess(
                        &raw_text,
                        &filler_words,
                        resolved_remove_fillers,
                        &vocab_replacements,
                        &source_formatting,
                        if translation_language.is_some() {
                            &[]
                        } else {
                            &compiled_transforms
                        },
                    );

                    // Self-correction cleanup. Honors the style's CorrectionOverride:
                    //   Inherit  → use global self_correction toggle + default prompt
                    //   Disabled → skip entirely
                    //   Casual/Formal/Custom → run with overridden prompt (still gated
                    //                          on global toggle so a user with global
                    //                          correction off isn't surprised)
                    let text = {
                        let (self_correction_global, voice_commands_enabled, voice_commands_prompt) = {
                            let settings = lock_or_recover(&state_arc.settings);
                            (
                                settings.self_correction,
                                settings.voice_commands_enabled,
                                settings.voice_commands_prompt.clone(),
                            )
                        };

                        let (should_correct, custom_prompt) = match &correction_override {
                            CorrectionOverride::Disabled => (false, None),
                            CorrectionOverride::Inherit => (self_correction_global, None),
                            CorrectionOverride::Casual => (
                                self_correction_global,
                                Some(correction::engine::CASUAL_SYSTEM_PROMPT),
                            ),
                            CorrectionOverride::Formal => (
                                self_correction_global,
                                Some(correction::engine::FORMAL_SYSTEM_PROMPT),
                            ),
                            CorrectionOverride::Custom { prompt } => {
                                (self_correction_global, Some(prompt.as_str()))
                            }
                        };

                        if voice_commands_enabled && !should_correct {
                            log::debug!(
                                "Voice commands enabled but correction stage skipped (style override or global toggle off / disabled); commands will not apply this utterance"
                            );
                        }

                        if should_correct && !text.is_empty() {
                            tray::set_tray_status(&app_clone, "Magpie \u{2014} Cleaning up...");
                            events::emit_event(&app_clone, event_names::CORRECTION_STARTED, ());

                            // Memory Saver may have unloaded the correction
                            // model — bring it back before reading the guards.
                            crate::model_loading::ensure_correction_loaded(&state_arc);

                            let backend_guard = lock_or_recover(&state_arc.llama_backend);
                            let mut model_guard = lock_or_recover(&state_arc.correction_model);

                            if let (Some(backend), Some(model)) =
                                (backend_guard.as_ref(), model_guard.as_mut())
                            {
                                // Compose the final system prompt. If the style
                                // carries writing samples, augment whichever
                                // base prompt was selected (Inherit → default,
                                // Casual/Formal/Custom → that one). If voice
                                // commands are enabled, also append the commands
                                // instruction block before the voice samples so
                                // the voice block stays closest to the user input.
                                let base_prompt: &str = match custom_prompt {
                                    Some(p) => p,
                                    None => correction::engine::SYSTEM_PROMPT,
                                };
                                let commands_owned;
                                let after_commands: &str = if voice_commands_enabled {
                                    let instructions: &str = voice_commands_prompt
                                        .as_deref()
                                        .map(str::trim)
                                        .filter(|s| !s.is_empty())
                                        .unwrap_or(correction::engine::VOICE_COMMANDS_INSTRUCTIONS);
                                    commands_owned =
                                        correction::engine::augment_prompt_with_commands(
                                            base_prompt,
                                            instructions,
                                        );
                                    commands_owned.as_str()
                                } else {
                                    base_prompt
                                };
                                let voice_owned;
                                let final_prompt: &str = if writing_samples.is_empty() {
                                    after_commands
                                } else {
                                    voice_owned = correction::engine::augment_prompt_with_voice(
                                        after_commands,
                                        &writing_samples,
                                    );
                                    voice_owned.as_str()
                                };
                                let result = correction::engine::correct_transcription_with_prompt(
                                    backend,
                                    model,
                                    &text,
                                    final_prompt,
                                );
                                match result {
                                    Ok(corrected) if !corrected.is_empty() => {
                                        log::info!(
                                            "Self-correction: \"{}\" -> \"{}\"",
                                            text,
                                            corrected
                                        );
                                        events::emit_event(
                                            &app_clone,
                                            event_names::CORRECTION_COMPLETE,
                                            (),
                                        );
                                        corrected
                                    }
                                    Ok(_) => {
                                        log::warn!(
                                            "Correction produced empty text, using original"
                                        );
                                        text
                                    }
                                    Err(e) => {
                                        log::warn!("Correction failed, using original: {}", e);
                                        text
                                    }
                                }
                            } else {
                                log::debug!("Self-correction requested but no model loaded");
                                text
                            }
                        } else {
                            text
                        }
                    };

                    let text = if let Some(target) = translation_language.as_deref() {
                        if text.is_empty() {
                            text
                        } else {
                            events::emit_event(&app_clone, event_names::TRANSLATION_STARTED, ());
                            crate::model_loading::ensure_correction_loaded(&state_arc);
                            let backend = lock_or_recover(&state_arc.llama_backend);
                            let mut model = lock_or_recover(&state_arc.correction_model);
                            let translated = match (backend.as_ref(), model.as_mut()) {
                                (Some(backend), Some(model)) => {
                                    correction::engine::translate_transcription(
                                        backend,
                                        model,
                                        &text,
                                        target,
                                        &CancellationToken::new(),
                                    )
                                }
                                _ => Err(correction::CorrectionError::NotLoaded),
                            };
                            drop(model);
                            drop(backend);
                            events::emit_event(&app_clone, event_names::TRANSLATION_COMPLETE, ());
                            match translated {
                                Ok(translated) => postprocess::postprocess(
                                    &translated,
                                    &[],
                                    false,
                                    &[],
                                    &formatting,
                                    &compiled_transforms,
                                ),
                                Err(e) => {
                                    // Do not silently paste source text when translation was requested.
                                    log::warn!("Translation failed: {}", e);
                                    let message = match e {
                                        correction::CorrectionError::NotLoaded => "Select a local language model in Transcription settings to translate.".to_string(),
                                        other => format!("Translation failed: {other}. Your source transcript was kept; nothing was pasted."),
                                    };
                                    events::emit_event(
                                        &app_clone,
                                        event_names::TRANSCRIPTION_ERROR,
                                        TranscriptionError { error: message },
                                    );
                                    had_error = true;
                                    text
                                }
                            }
                        }
                    } else {
                        text
                    };

                    if !text.is_empty() {
                        // Store last transcription
                        {
                            let mut last = lock_or_recover(&state_arc.last_transcription);
                            *last = text.clone();
                        }

                        // Preserve the source in history on translation failure, but never
                        // paste it or report it as a successful translation.
                        if !had_error {
                            // Paste into active app
                            if let Err(e) = output::paste::paste_text(&app_clone, &text) {
                                log::error!("Failed to paste text: {}", e);
                            } else {
                                log::info!("Pasted {} chars", text.len());

                                // Start correction detection if vocabulary learning is enabled
                                // (style/profile override applied during resolution).
                                if vocab_learning_enabled && translation_language.is_none() {
                                    let captured_app = {
                                        let lock =
                                            lock_or_recover(&state_arc.current_recording_app);
                                        lock.clone()
                                    };
                                    correction_detector::start_detection(
                                        text.clone(),
                                        state_arc.clone(),
                                        app_clone.clone(),
                                        captured_app,
                                    );
                                }
                            }

                            events::emit_event(
                                &app_clone,
                                event_names::TRANSCRIPTION_COMPLETE,
                                TranscriptionResult {
                                    text: text.clone(),
                                    duration_ms,
                                },
                            );
                        }

                        // Append to on-disk history (best-effort). This runs
                        // after the paste so the disk write doesn't delay it.
                        // Two scopes so neither guard is held across the next
                        // lock: keeps settings → history on rank 1 → 7.5.
                        // Skip entirely when the user has disabled history
                        // (or set the cap to 0 via a hand edit).
                        let (history_enabled, history_cap) = {
                            let s = lock_or_recover(&state_arc.settings);
                            (
                                s.history_enabled && s.history_max_entries > 0,
                                s.history_max_entries as usize,
                            )
                        };
                        if history_enabled {
                            {
                                let mut hist = lock_or_recover(&state_arc.history);
                                hist.push(text, duration_ms, history_cap);
                                if let Err(e) = hist.save() {
                                    log::warn!("Failed to persist transcription history: {}", e);
                                }
                            }
                            events::emit_event(&app_clone, event_names::HISTORY_ENTRY_ADDED, ());
                        }
                    } else {
                        log::info!("Transcription produced empty text after post-processing");
                        events::emit_event(
                            &app_clone,
                            event_names::TRANSCRIPTION_COMPLETE,
                            TranscriptionResult {
                                text: String::new(),
                                duration_ms,
                            },
                        );
                    }
                }
                Err(e) => {
                    log::error!("Transcription failed: {}", e);
                    events::emit_event(
                        &app_clone,
                        event_names::TRANSCRIPTION_ERROR,
                        TranscriptionError {
                            error: e.to_string(),
                        },
                    );
                    had_error = true;
                }
            }
        } else {
            log::warn!("Cannot transcribe: no transcription backend loaded");
            events::emit_event(
                &app_clone,
                event_names::TRANSCRIPTION_ERROR,
                TranscriptionError {
                    error: "No model loaded".to_string(),
                },
            );
            had_error = true;
        }

        state_arc.set_processing(false);
        tray::set_tray_icon(&app_clone, TrayState::Idle);
        tray::set_tray_status(&app_clone, "Magpie — Ready");
        // On error, leave the overlay visible briefly so the auto-dismissing
        // error pill (OverlayApp.vue) is actually seen. On success, hide
        // immediately — the result has already been pasted into the active app.
        if had_error {
            let app_for_hide = app_clone.clone();
            tauri::async_runtime::spawn(async move {
                tokio::time::sleep(std::time::Duration::from_millis(4500)).await;
                overlay::hide_overlay(&app_for_hide);
            });
        } else {
            overlay::hide_overlay(&app_clone);
        }

        // Drain any backend reload deferred by the encoder-backfill path
        // (see lib.rs::reload_backend_after_backfill). At this point we're
        // idle: recording=false, processing=false. Schedule on the async
        // runtime so the spawn_blocking task can return immediately.
        let app_for_flush = app_clone.clone();
        let state_for_flush = state_arc.clone();
        tauri::async_runtime::spawn(async move {
            crate::flush_pending_reload(app_for_flush, state_for_flush).await;
        });
    });

    Ok(())
}

#[tauri::command]
pub async fn toggle_recording(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    if state.is_recording() {
        stop_recording(app, state).await
    } else {
        start_recording(app, state).await
    }
}

/// Discard the current recording without transcribing. Bound to Escape via a
/// global shortcut registered in `start_recording`. The captured audio is
/// dropped, the streaming worker is torn down, and the app returns to idle —
/// no `transcription-started` event, no paste.
#[tauri::command]
pub async fn cancel_recording(
    app: AppHandle,
    state: State<'_, Arc<AppState>>,
) -> Result<(), CommandError> {
    if !state.is_recording() {
        return Err(CommandError::InvalidArgument {
            message: "Not recording".into(),
        });
    }

    // Drop the audio stream — mirrors stop_recording's first step.
    {
        let mut active = lock_or_recover(&state.active_stream);
        *active = None;
    }
    state.set_recording(false);

    // Tear down the streaming worker. partial_cancel aborts any in-flight
    // whisper.cpp call; cancel signals the loop to exit. 2s timeout bounds
    // the wait if a stuck inference somehow ignores the abort.
    let streaming_handle = lock_or_recover(&state.streaming_handle).take();
    if let Some(h) = streaming_handle {
        h.partial_cancel.cancel();
        h.cancel.cancel();
        let _ = tokio::time::timeout(std::time::Duration::from_millis(2000), h.join).await;
    }

    // Discard the captured audio — the whole point of "cancel" is to make
    // sure nothing reaches the transcription pipeline.
    {
        let mut buffer = lock_or_recover(&state.audio_buffer);
        buffer.clear();
    }

    // Release the global Escape binding so the key behaves normally again.
    unregister_escape_shortcut(&app);

    tray::set_tray_icon(&app, TrayState::Idle);
    tray::set_tray_status(&app, "Magpie — Ready");
    overlay::hide_overlay(&app);
    // RECORDING_STOPPED transitions the frontend to idle (no TRANSCRIPTION_STARTED
    // follows, so `processing` stays false — the overlay/popover both go quiet).
    events::emit_event(&app, event_names::RECORDING_STOPPED, ());

    log::info!("Recording cancelled by user (Escape)");
    Ok(())
}

/// Register Escape as a global shortcut that cancels the current recording.
/// Called from `start_recording`; torn down in `stop_recording` and
/// `cancel_recording` so the binding only exists while audio is being
/// captured. Outside the recording window, Escape passes through to whichever
/// app has focus.
fn register_escape_shortcut(app: &AppHandle) -> Result<(), CommandError> {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut, ShortcutState};

    let escape_shortcut: Shortcut =
        "Escape"
            .parse()
            .map_err(|e| CommandError::InvalidArgument {
                message: format!("Failed to parse Escape shortcut: {e}"),
            })?;

    app.global_shortcut()
        .on_shortcut(escape_shortcut, |app, _shortcut, event| {
            if event.state == ShortcutState::Pressed {
                let app_clone = app.clone();
                tauri::async_runtime::spawn(async move {
                    let state = app_clone.state::<Arc<AppState>>();
                    if let Err(e) = cancel_recording(app_clone.clone(), state).await {
                        // "Not recording" is the expected error if the user
                        // mashes Escape after the recording already ended;
                        // log at debug so we don't pollute the log on the
                        // common race.
                        log::debug!("Escape cancel: {}", e);
                    }
                });
            }
        })
        .map_err(|e| CommandError::other(format!("Failed to register Escape shortcut: {e}")))?;

    log::debug!("Escape registered as cancel-recording shortcut");
    Ok(())
}

/// Idempotent teardown of the Escape cancel-recording shortcut. Silently
/// no-ops if Escape isn't currently bound.
fn unregister_escape_shortcut(app: &AppHandle) {
    use tauri_plugin_global_shortcut::{GlobalShortcutExt, Shortcut};

    if let Ok(escape_shortcut) = "Escape".parse::<Shortcut>() {
        let _ = app.global_shortcut().unregister(escape_shortcut);
    }
}
