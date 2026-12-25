use std::borrow::Cow;

use vivid_protocol::input::{InputEvent, InputTuple};
use vivid_protocol::revision::{GrantGeneration, InputEpoch, SurfaceGeneration};
use winit::event::{ElementState, KeyEvent};
#[cfg(target_os = "macos")]
use winit::keyboard::ModifiersKeyState;
use winit::keyboard::{Key, KeyCode, KeyLocation, ModifiersState, NamedKey, PhysicalKey};
#[cfg(target_os = "macos")]
use winit::platform::macos::OptionAsAlt;

use crate::terminal::event::EventListener;
use crate::terminal::term::TermMode;
use winit::platform::modifier_supplement::KeyEventExtModifierSupplement;

use crate::clipboard_prompt::KeyAnswer;
use crate::config::{Action, BindingKey, BindingMode, KeyBinding};
use crate::event::TYPING_SEARCH_DELAY;
use crate::input::{ActionContext, Execute, Processor};
use crate::scheduler::{TimerId, Topic};

#[cfg(any(target_os = "macos", windows))]
fn terminal_key(key: &KeyEvent, mods: ModifiersState) -> vivid_protocol::terminal_input::Key {
    use vivid_protocol::terminal_input::{Key as TypedKey, KeyLocation as Location, KeyPhase};
    let usage = match key.physical_key {
        PhysicalKey::Code(code) => crate::vivid::hid::usage(code).unwrap_or(0),
        _ => 0,
    };
    let logical = match key.logical_key.as_ref() {
        Key::Character(text) if text.chars().count() == 1 => text.to_owned(),
        Key::Dead(_) => "Dead".into(),
        Key::Named(name) => {
            let name = format!("{name:?}");
            if matches!(
                name.as_str(),
                "Escape"
                    | "Enter"
                    | "Tab"
                    | "Backspace"
                    | "Delete"
                    | "Insert"
                    | "Home"
                    | "End"
                    | "PageUp"
                    | "PageDown"
                    | "ArrowLeft"
                    | "ArrowRight"
                    | "ArrowUp"
                    | "ArrowDown"
                    | "Shift"
                    | "Control"
                    | "Alt"
                    | "Meta"
                    | "AltGraph"
                    | "CapsLock"
                    | "NumLock"
                    | "ScrollLock"
                    | "PrintScreen"
                    | "Pause"
                    | "ContextMenu"
            ) || name
                .strip_prefix('F')
                .and_then(|name| name.parse::<u8>().ok())
                .is_some_and(|index| (1..=35).contains(&index))
            {
                name
            } else if matches!(key.logical_key, Key::Named(NamedKey::Super)) {
                "Meta".into()
            } else {
                String::new()
            }
        },
        _ => String::new(),
    };
    let location = match key.location {
        KeyLocation::Standard => Location::Standard,
        KeyLocation::Left => Location::Left,
        KeyLocation::Right => Location::Right,
        KeyLocation::Numpad => Location::Numpad,
    };
    let phase = if key.state == ElementState::Released {
        KeyPhase::Release
    } else if key.repeat {
        KeyPhase::Repeat
    } else {
        KeyPhase::Press
    };
    #[cfg(target_os = "macos")]
    let caps_lock = objc2_app_kit::NSEvent::modifierFlags_class()
        .contains(objc2_app_kit::NSEventModifierFlags::CapsLock);
    #[cfg(windows)]
    let caps_lock = {
        use windows_sys::Win32::UI::Input::KeyboardAndMouse::{GetKeyState, VK_CAPITAL};
        // SAFETY: The UI thread queries the current keyboard message's scalar toggle state.
        unsafe { GetKeyState(i32::from(VK_CAPITAL)) & 1 != 0 }
    };
    let modifiers = u8::from(mods.shift_key())
        | (u8::from(mods.control_key()) << 1)
        | (u8::from(mods.alt_key()) << 2)
        | (u8::from(mods.super_key()) << 3)
        | (u8::from(caps_lock) << 4);
    TypedKey { usage, logical, location, modifiers, phase }
}

impl<T: EventListener, A: ActionContext<T>> Processor<T, A> {
    /// Process key input.
    pub fn key_input(&mut self, key: KeyEvent) {
        // A desktop-input grant takes the key first: desktop §7 wants physical transitions with
        // synthetic repeat suppressed, and a terminal target never holds a grant, so this is
        // inert for an ordinary window.
        if self.forward_desktop_key(&key) {
            return;
        }

        // IME input will be applied on commit and shouldn't trigger key bindings.
        if self.ctx.display().ime.preedit().is_some() {
            #[cfg(any(target_os = "macos", windows))]
            if key.state == ElementState::Released
                && self.ctx.terminal_input_enabled()
                && !self.ctx.search_active()
                && !self.ctx.display().hint_state.active()
                && self.ctx.display().command_palette().is_none()
                && self.ctx.display().clipboard_prompt().is_none()
            {
                let key = terminal_key(&key, self.ctx.modifiers().state());
                self.ctx.terminal_gesture(crate::terminal::event_loop::TerminalGesture::key(
                    key,
                    None,
                    Vec::new(),
                ));
            }
            return;
        }

        let mode = *self.ctx.terminal().mode();
        let mods = self.ctx.modifiers().state();

        // A clipboard prompt is modal and sits above the palette: it takes every key until it is
        // answered, and releases go nowhere.
        if self.ctx.display().clipboard_prompt().is_some() {
            if key.state == ElementState::Pressed {
                let text = key.text_with_all_modifiers().unwrap_or_default();
                self.apply_clipboard_prompt_key(&key.logical_key, text, mods);
            }
            return;
        }

        // The command palette is modal: while it is open it takes every key, and releases go
        // nowhere, so no half of a keystroke leaks to the terminal.
        if self.ctx.display().command_palette().is_some() {
            if key.state == ElementState::Pressed {
                let toggles = self.key_triggers(&key, &Action::ToggleCommandPalette);
                let text = key.text_with_all_modifiers().unwrap_or_default();
                let command = palette_command(&key.logical_key, text, mods, toggles);
                self.apply_palette_command(command, text);
            }
            return;
        }

        if key.state == ElementState::Released {
            if !self.ctx.search_active() && self.forward_overlay_key(&key) {
                return;
            }
            self.key_release(key, mode, mods);
            return;
        }

        let text = key.text_with_all_modifiers().unwrap_or_default();

        // All key bindings are disabled while a hint is being selected.
        if self.ctx.display().hint_state.active() {
            for character in text.chars() {
                self.ctx.hint_input(character);
            }
            return;
        }

        // Reset search delay when the user is still typing.
        self.reset_search_delay();

        // Key bindings suppress the character input.
        if self.process_key_bindings(&key) {
            return;
        }

        if self.ctx.search_active() {
            for character in text.chars() {
                self.ctx.search_input(character);
            }

            return;
        }

        // Mask `Alt` modifier from input when we won't send esc.
        if self.forward_overlay_key(&key) {
            return;
        }
        let mods = if self.alt_send_esc(&key, text) { mods } else { mods & !ModifiersState::ALT };

        let build_key_sequence = Self::should_build_sequence(&key, text, mode, mods);
        let is_modifier_key = Self::is_modifier_key(&key);

        #[cfg(any(target_os = "macos", windows))]
        let terminal_key = self.ctx.terminal_input_enabled().then(|| {
            let native_mods = self.ctx.modifiers().state();
            let commit = (!native_mods.control_key() && !native_mods.super_key())
                .then_some(key.text.as_ref())
                .flatten()
                .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
                .map(ToString::to_string);
            (terminal_key(&key, native_mods), commit)
        });

        let bytes = if build_key_sequence {
            build_sequence(key, mods, mode)
        } else {
            let mut bytes = Vec::with_capacity(text.len() + 1);
            if mods.alt_key() {
                bytes.push(b'\x1b');
            }

            bytes.extend_from_slice(text.as_bytes());
            if key.logical_key == Key::Named(NamedKey::Enter) && sends_newline(mode) {
                bytes.push(b'\n');
            }
            bytes
        };

        #[cfg(any(target_os = "macos", windows))]
        if let Some((key, commit)) = terminal_key {
            if !is_modifier_key && !bytes.is_empty() {
                self.ctx.on_terminal_input_start();
            }
            self.ctx.terminal_gesture(crate::terminal::event_loop::TerminalGesture::key(
                key, commit, bytes,
            ));
            return;
        }
        // Write only if we have something to write.
        if !bytes.is_empty() {
            // Don't clear selection/scroll down when writing escaped modifier keys.
            if !is_modifier_key {
                self.ctx.on_terminal_input_start();
            }
            self.ctx.write_to_pty(bytes);
        }
    }

    /// Route physical transitions and committed text to the focused pane overlay.
    fn forward_overlay_key(&mut self, key: &KeyEvent) -> bool {
        let physical = match key.physical_key {
            PhysicalKey::Code(code) => crate::vivid::hid::usage(code).map(u32::from).unwrap_or(0),
            _ => 0,
        };
        let down = key.state == ElementState::Pressed;
        let modifiers = crate::vivid::hid::modifiers(self.ctx.modifiers().state());
        let consumed = self.ctx.overlay_keyboard(
            vivid_protocol::overlay::Event::Key { physical, down, repeat: key.repeat, modifiers },
            key.logical_key == Key::Named(NamedKey::Escape),
        );
        if consumed
            && down
            && let Some(text) = key
                .text
                .as_ref()
                .filter(|text| !text.is_empty() && !text.chars().any(char::is_control))
        {
            self.ctx
                .overlay_keyboard(vivid_protocol::overlay::Event::Text(text.to_string()), false);
        }
        consumed
    }

    /// Send one physical key transition to a producer holding a desktop-input grant.
    ///
    /// Returns whether the key was consumed. Synthetic repeat is suppressed because desktop §7
    /// makes repeat the producer's policy, applied under its own layout.
    fn forward_desktop_key(&mut self, key: &KeyEvent) -> bool {
        if key.repeat {
            return false;
        }
        let PhysicalKey::Code(code) = key.physical_key else {
            return false;
        };
        let Some(usage) = crate::vivid::hid::usage(code) else {
            return false;
        };
        // The binding tuple is stamped by the session that actually holds the grant, so the
        // placeholder here is never what reaches the wire.
        self.ctx.send_desktop_input(InputEvent::Key {
            binding: InputTuple {
                producer_epoch: InputEpoch::ZERO,
                grant_generation: GrantGeneration::ZERO,
                context_id: 0,
                surface_id: 0,
                surface_generation: SurfaceGeneration::ZERO,
            },
            usage,
            pressed: key.state == ElementState::Pressed,
        })
    }

    fn alt_send_esc(&mut self, key: &KeyEvent, text: &str) -> bool {
        #[cfg(not(target_os = "macos"))]
        let alt_send_esc = self.ctx.modifiers().state().alt_key();

        #[cfg(target_os = "macos")]
        let alt_send_esc = {
            let option_as_alt = self.ctx.config().window.option_as_alt();
            self.ctx.modifiers().state().alt_key()
                && (option_as_alt == OptionAsAlt::Both
                    || (option_as_alt == OptionAsAlt::OnlyLeft
                        && self.ctx.modifiers().lalt_state() == ModifiersKeyState::Pressed)
                    || (option_as_alt == OptionAsAlt::OnlyRight
                        && self.ctx.modifiers().ralt_state() == ModifiersKeyState::Pressed))
        };

        match key.logical_key {
            Key::Named(named) => {
                if named.to_text().is_some() {
                    alt_send_esc
                } else {
                    // Treat `Alt` as modifier for named keys without text, like ArrowUp.
                    self.ctx.modifiers().state().alt_key()
                }
            },
            _ => alt_send_esc && text.chars().count() == 1,
        }
    }

    fn is_modifier_key(key: &KeyEvent) -> bool {
        matches!(
            key.logical_key.as_ref(),
            Key::Named(NamedKey::Shift)
                | Key::Named(NamedKey::Control)
                | Key::Named(NamedKey::Alt)
                | Key::Named(NamedKey::Super)
        )
    }

    /// Check whether we should try to build escape sequence for the [`KeyEvent`].
    fn should_build_sequence(
        key: &KeyEvent,
        text: &str,
        mode: TermMode,
        mods: ModifiersState,
    ) -> bool {
        if mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC) {
            return true;
        }

        let disambiguate = mode.contains(TermMode::DISAMBIGUATE_ESC_CODES)
            && (key.logical_key == Key::Named(NamedKey::Escape)
                || key.location == KeyLocation::Numpad
                || (!mods.is_empty()
                    && (mods != ModifiersState::SHIFT
                        || matches!(
                            key.logical_key,
                            Key::Named(NamedKey::Tab)
                                | Key::Named(NamedKey::Enter)
                                | Key::Named(NamedKey::Backspace)
                        ))));

        match key.logical_key {
            _ if disambiguate => true,
            // Exclude all the named keys unless they have textual representation.
            Key::Named(named) => named.to_text().is_none(),
            _ => text.is_empty(),
        }
    }

    /// Whether `key` triggers a binding for `action` in the current mode.
    fn key_triggers(&mut self, key: &KeyEvent, action: &Action) -> bool {
        let mode = BindingMode::new(self.ctx.terminal().mode(), self.ctx.search_active());
        let mods = self.ctx.modifiers().state();
        let logical_key = binding_logical_key(key, mods);
        self.ctx.config().key_bindings().iter().filter(|binding| binding.action == *action).any(
            |binding| {
                let trigger = match &binding.trigger {
                    BindingKey::Scancode(_) => BindingKey::Scancode(key.physical_key),
                    _ => BindingKey::Keycode {
                        key: logical_key.clone(),
                        location: key.location.into(),
                    },
                };
                binding.is_triggered_by(mode, mods, &trigger)
            },
        )
    }

    /// Apply one key press to the open clipboard prompt.
    fn apply_clipboard_prompt_key(&mut self, key: &Key, text: &str, mods: ModifiersState) {
        let Some(prompt) = self.ctx.display().clipboard_prompt_mut() else { return };
        match prompt.answer_for_key(key, text, mods) {
            KeyAnswer::Answer(confirm) => self.ctx.answer_clipboard_prompt(confirm),
            KeyAnswer::SwitchFocus => {
                prompt.switch_focus();
                self.ctx.mark_dirty();
            },
            KeyAnswer::Ignore => (),
        }
    }

    /// Apply one key press to the open command palette; running an entry closes it first.
    fn apply_palette_command(&mut self, command: PaletteCommand, text: &str) {
        let display = self.ctx.display();
        match command {
            PaletteCommand::Close => {
                display.close_command_palette();
            },
            PaletteCommand::Run => {
                let action = display
                    .command_palette()
                    .and_then(|palette| palette.selected())
                    .map(|entry| entry.action.clone());
                display.close_command_palette();
                self.ctx.mark_dirty();
                if let Some(action) = action {
                    action.execute(&mut self.ctx);
                }
                return;
            },
            PaletteCommand::Ignore => return,
            edit => {
                let Some(palette) = display.command_palette_mut() else { return };
                match edit {
                    PaletteCommand::Move(delta) => palette.move_selection(delta),
                    PaletteCommand::Page(forward) => palette.page(forward),
                    PaletteCommand::Backspace => palette.backspace(),
                    PaletteCommand::DeleteWord => palette.delete_word(),
                    PaletteCommand::Clear => palette.clear(),
                    PaletteCommand::Insert => palette.insert(text),
                    PaletteCommand::Close | PaletteCommand::Run | PaletteCommand::Ignore => (),
                }
            },
        }
        self.ctx.mark_dirty();
    }

    /// Attempt to find a binding and execute its action.
    ///
    /// The provided mode, mods, and key must match what is allowed by a binding
    /// for its action to be executed.
    fn process_key_bindings(&mut self, key: &KeyEvent) -> bool {
        let mode = BindingMode::new(self.ctx.terminal().mode(), self.ctx.search_active());
        let mods = self.ctx.modifiers().state();

        // Don't suppress char if no bindings were triggered.
        let mut suppress_chars = None;

        let logical_key = binding_logical_key(key, mods);

        // Get the action of a key binding.
        let mut binding_action = |binding: &KeyBinding| {
            let key = match (&binding.trigger, &logical_key) {
                (BindingKey::Scancode(_), _) => BindingKey::Scancode(key.physical_key),
                (_, code) => {
                    BindingKey::Keycode { key: code.clone(), location: key.location.into() }
                },
            };

            if binding.is_triggered_by(mode, mods, &key) {
                // Pass through the key if any of the bindings has the `ReceiveChar` action.
                *suppress_chars.get_or_insert(true) &= binding.action != Action::ReceiveChar;

                // Binding was triggered; run the action.
                Some(binding.action.clone())
            } else {
                None
            }
        };

        // Trigger matching key bindings.
        for i in 0..self.ctx.config().key_bindings().len() {
            let binding = &self.ctx.config().key_bindings()[i];
            if let Some(action) = binding_action(binding) {
                action.execute(&mut self.ctx);
            }
        }

        // Trigger key bindings for hints.
        for i in 0..self.ctx.config().hints.enabled.len() {
            let hint = &self.ctx.config().hints.enabled[i];
            let binding = match hint.binding.as_ref() {
                Some(binding) => binding.key_binding(hint),
                None => continue,
            };

            if let Some(action) = binding_action(binding) {
                action.execute(&mut self.ctx);
            }
        }

        suppress_chars.unwrap_or(false)
    }

    /// Handle key release.
    fn key_release(&mut self, key: KeyEvent, mode: TermMode, mods: ModifiersState) {
        if self.ctx.search_active() || self.ctx.display().hint_state.active() {
            return;
        }

        #[cfg(any(target_os = "macos", windows))]
        let typed = self.ctx.terminal_input_enabled().then(|| terminal_key(&key, mods));
        let reports_event = mode.contains(TermMode::REPORT_EVENT_TYPES)
            && (mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC)
                || !matches!(
                    key.logical_key.as_ref(),
                    Key::Named(NamedKey::Enter | NamedKey::Tab | NamedKey::Backspace)
                ));
        let bytes = if reports_event {
            let text = key.text_with_all_modifiers().unwrap_or_default();
            let mods =
                if self.alt_send_esc(&key, text) { mods } else { mods & !ModifiersState::ALT };
            build_sequence(key, mods, mode)
        } else {
            Vec::new()
        };
        #[cfg(any(target_os = "macos", windows))]
        if let Some(key) = typed {
            self.ctx.terminal_gesture(crate::terminal::event_loop::TerminalGesture::key(
                key, None, bytes,
            ));
            return;
        }
        if !bytes.is_empty() {
            self.ctx.write_to_pty(bytes);
        }
    }

    /// Reset search delay.
    fn reset_search_delay(&mut self) {
        if self.ctx.search_active() {
            let timer_id = TimerId::new(Topic::DelayedSearch, self.ctx.window().id());
            let scheduler = self.ctx.scheduler_mut();
            if let Some(timer) = scheduler.unschedule(timer_id) {
                scheduler.schedule(timer.event, TYPING_SEARCH_DELAY, false, timer.id);
            }
        }
    }

    /// Process a neutral IPC key through Vivido bindings/search/hints without mutating the
    /// persistent physical modifier state. Bytes that fall through are returned for tagged PTY
    /// delivery by the automation layer.
    #[cfg(any(unix, windows))]
    pub fn ipc_key_input(
        &mut self,
        key: &str,
        modifiers: &[String],
        repeated: bool,
    ) -> Result<Option<Vec<u8>>, crate::polling::ipc::IpcError> {
        let mods = ipc_modifier_state(modifiers)?;
        let (logical_key, location) = ipc_logical_key(key)?;
        let mode = *self.ctx.terminal().mode();
        let text = match &logical_key {
            Key::Character(text) => text.to_string(),
            Key::Named(named) => named.to_text().unwrap_or_default().to_owned(),
            _ => String::new(),
        };

        if self.ctx.display().clipboard_prompt().is_some() {
            self.apply_clipboard_prompt_key(&logical_key, &text, mods);
            return Ok(None);
        }

        if self.ctx.display().hint_state.active() {
            for character in text.chars() {
                self.ctx.hint_input(character);
            }
            return Ok(None);
        }

        self.reset_search_delay();
        let binding_mode = BindingMode::new(self.ctx.terminal().mode(), self.ctx.search_active());
        let binding_key = match &logical_key {
            Key::Character(character) => Key::Character(character.to_lowercase().into()),
            logical_key => logical_key.clone(),
        };
        let trigger = BindingKey::Keycode { key: binding_key, location: location.into() };

        if self.ctx.display().command_palette().is_some() {
            let toggles = self.ctx.config().key_bindings().iter().any(|binding| {
                binding.action == Action::ToggleCommandPalette
                    && binding.is_triggered_by(binding_mode, mods, &trigger)
            });
            self.apply_palette_command(palette_command(&logical_key, &text, mods, toggles), &text);
            return Ok(None);
        }

        let bindings = self.ctx.config().key_bindings().to_vec();
        let hint_bindings: Vec<_> = self
            .ctx
            .config()
            .hints
            .enabled
            .iter()
            .filter_map(|hint| {
                hint.binding.as_ref().map(|binding| binding.key_binding(hint).clone())
            })
            .collect();
        let mut suppress = None;
        for binding in bindings.into_iter().chain(hint_bindings) {
            if binding.is_triggered_by(binding_mode, mods, &trigger) {
                *suppress.get_or_insert(true) &= binding.action != Action::ReceiveChar;
                binding.action.execute(&mut self.ctx);
            }
        }
        if suppress == Some(true) {
            return Ok(None);
        }

        if self.ctx.search_active() {
            for character in text.chars() {
                self.ctx.search_input(character);
            }
            return Ok(None);
        }

        // UI-routed automation follows the same overlay path as a native winit key. A single IPC
        // request is a complete keystroke, so close the physical transition immediately after its
        // optional committed text; this also prevents a failed test from leaving a held key.
        let physical = ipc_hid_usage(key);
        let overlay_modifiers = mods.bits();
        let escape = logical_key == Key::Named(NamedKey::Escape);
        if self.ctx.overlay_keyboard(
            vivid_protocol::overlay::Event::Key {
                physical,
                down: true,
                repeat: repeated,
                modifiers: overlay_modifiers,
            },
            escape,
        ) {
            if !mods.intersects(ModifiersState::CONTROL | ModifiersState::SUPER)
                && !text.is_empty()
                && !text.chars().any(char::is_control)
            {
                self.ctx.overlay_keyboard(vivid_protocol::overlay::Event::Text(text), false);
            }
            self.ctx.overlay_keyboard(
                vivid_protocol::overlay::Event::Key {
                    physical,
                    down: false,
                    repeat: false,
                    modifiers: overlay_modifiers,
                },
                escape,
            );
            return Ok(None);
        }

        let bytes = encode_ipc_key_event(key, modifiers, mode, repeated)?;
        if !bytes.is_empty() {
            self.ctx.on_terminal_input_start();
        }
        Ok(Some(bytes))
    }
}

/// HID usage for the deterministic UI-automation keyboard subset.
#[cfg(any(unix, windows))]
fn ipc_hid_usage(key: &str) -> u32 {
    let mut chars = key.chars();
    if let (Some(character), None) = (chars.next(), chars.next()) {
        return match character.to_ascii_lowercase() {
            'a'..='z' => u32::from(character.to_ascii_lowercase()) - u32::from('a') + 4,
            '1'..='9' => u32::from(character) - u32::from('1') + 30,
            '0' => 39,
            ' ' => 44,
            '-' => 45,
            '=' => 46,
            '[' => 47,
            ']' => 48,
            '\\' => 49,
            ';' => 51,
            '\'' => 52,
            '`' => 53,
            ',' => 54,
            '.' => 55,
            '/' => 56,
            _ => 0,
        };
    }
    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    match normalized.as_str() {
        "enter" | "return" => 40,
        "escape" | "esc" => 41,
        "backspace" => 42,
        "tab" => 43,
        "insert" => 73,
        "home" => 74,
        "pageup" => 75,
        "delete" | "del" => 76,
        "end" => 77,
        "pagedown" => 78,
        "arrowright" | "right" => 79,
        "arrowleft" | "left" => 80,
        "arrowdown" | "down" => 81,
        "arrowup" | "up" => 82,
        _ => normalized
            .strip_prefix('f')
            .and_then(|number| number.parse::<u32>().ok())
            .and_then(|number| match number {
                1..=12 => Some(57 + number),
                13..=24 => Some(91 + number),
                _ => None,
            })
            .unwrap_or(0),
    }
}

/// Build a key's keyboard escape sequence based on the given `key`, `mods`, and `mode`.
///
/// The key sequences for `APP_KEYPAD` and alike are handled inside the bindings.
#[inline(never)]
fn build_sequence(key: KeyEvent, mods: ModifiersState, mode: TermMode) -> Vec<u8> {
    let mut modifiers = mods.into();

    let kitty_seq = mode.intersects(
        TermMode::REPORT_ALL_KEYS_AS_ESC
            | TermMode::DISAMBIGUATE_ESC_CODES
            | TermMode::REPORT_EVENT_TYPES,
    );

    let kitty_encode_all = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC);
    // The default parameter is 1, so we can omit it.
    let kitty_event_type = mode.contains(TermMode::REPORT_EVENT_TYPES)
        && (key.repeat || key.state == ElementState::Released);

    let context =
        SequenceBuilder { mode, modifiers, kitty_seq, kitty_encode_all, kitty_event_type };

    let associated_text = key.text_with_all_modifiers().filter(|text| {
        mode.contains(TermMode::REPORT_ASSOCIATED_TEXT)
            && key.state != ElementState::Released
            && !text.is_empty()
            && !is_control_character(text)
    });

    let sequence_base = context
        .try_build_numpad(&key)
        .or_else(|| context.try_build_named_kitty(&key))
        .or_else(|| context.try_build_named_normal(&key, associated_text.is_some()))
        .or_else(|| context.try_build_control_char_or_mod(&key, &mut modifiers))
        .or_else(|| context.try_build_textual(&key, associated_text));

    let (payload, terminator) = match sequence_base {
        Some(SequenceBase { payload, terminator }) => (payload, terminator),
        _ => return Vec::new(),
    };

    let mut payload = format!("\x1b[{payload}");

    // Add modifiers information.
    if kitty_event_type || !modifiers.is_empty() || associated_text.is_some() {
        payload.push_str(&format!(";{}", modifiers.encode_esc_sequence()));
    }

    // Push event type.
    if kitty_event_type {
        payload.push(':');
        let event_type = match key.state {
            _ if key.repeat => '2',
            ElementState::Pressed => '1',
            ElementState::Released => '3',
        };
        payload.push(event_type);
    }

    if let Some(text) = associated_text {
        let mut codepoints = text.chars().map(u32::from);
        if let Some(codepoint) = codepoints.next() {
            payload.push_str(&format!(";{codepoint}"));
        }
        for codepoint in codepoints {
            payload.push_str(&format!(":{codepoint}"));
        }
    }

    payload.push(terminator.encode_esc_sequence());

    payload.into_bytes()
}

/// Helper to build escape sequence payloads from [`KeyEvent`].
pub struct SequenceBuilder {
    mode: TermMode,
    /// The emitted sequence should follow the kitty keyboard protocol.
    kitty_seq: bool,
    /// Encode all the keys according to the protocol.
    kitty_encode_all: bool,
    /// Report event types.
    kitty_event_type: bool,
    modifiers: SequenceModifiers,
}

impl SequenceBuilder {
    /// Try building sequence from the event's emitting text.
    fn try_build_textual(
        &self,
        key: &KeyEvent,
        associated_text: Option<&str>,
    ) -> Option<SequenceBase> {
        let character = match key.logical_key.as_ref() {
            Key::Character(character) if self.kitty_seq => character,
            _ => return None,
        };

        if character.chars().count() == 1 {
            let shift = self.modifiers.contains(SequenceModifiers::SHIFT);

            let ch = character.chars().next().unwrap();
            let unshifted_ch = if shift { ch.to_lowercase().next().unwrap() } else { ch };

            let alternate_key_code = u32::from(ch);
            let mut unicode_key_code = u32::from(unshifted_ch);

            // Try to get the base for keys which change based on modifier, like `1` for `!`.
            //
            // However it should only be performed when `SHIFT` is pressed.
            if shift
                && alternate_key_code == unicode_key_code
                && let Key::Character(unmodded) = key.key_without_modifiers().as_ref()
            {
                unicode_key_code = u32::from(unmodded.chars().next().unwrap_or(unshifted_ch));
            }

            let payload = if self.mode.contains(TermMode::REPORT_ALTERNATE_KEYS) {
                let base = base_layout_key(key.physical_key);
                alternate_key_codes(unicode_key_code, alternate_key_code, base)
            } else {
                unicode_key_code.to_string()
            };

            Some(SequenceBase::new(payload.into(), SequenceTerminator::Kitty))
        } else if self.kitty_encode_all && associated_text.is_some() {
            // Fallback when need to report text, but we don't have any key associated with this
            // text.
            Some(SequenceBase::new("0".into(), SequenceTerminator::Kitty))
        } else {
            None
        }
    }

    /// Try building from numpad key.
    ///
    /// `None` is returned when the key is neither known nor numpad.
    fn try_build_numpad(&self, key: &KeyEvent) -> Option<SequenceBase> {
        if !self.kitty_seq || key.location != KeyLocation::Numpad {
            return None;
        }

        let base = match key.logical_key.as_ref() {
            Key::Character("0") => "57399",
            Key::Character("1") => "57400",
            Key::Character("2") => "57401",
            Key::Character("3") => "57402",
            Key::Character("4") => "57403",
            Key::Character("5") => "57404",
            Key::Character("6") => "57405",
            Key::Character("7") => "57406",
            Key::Character("8") => "57407",
            Key::Character("9") => "57408",
            Key::Character(".") => "57409",
            Key::Character("/") => "57410",
            Key::Character("*") => "57411",
            Key::Character("-") => "57412",
            Key::Character("+") => "57413",
            Key::Character("=") => "57415",
            Key::Named(named) => match named {
                NamedKey::Enter => "57414",
                NamedKey::ArrowLeft => "57417",
                NamedKey::ArrowRight => "57418",
                NamedKey::ArrowUp => "57419",
                NamedKey::ArrowDown => "57420",
                NamedKey::PageUp => "57421",
                NamedKey::PageDown => "57422",
                NamedKey::Home => "57423",
                NamedKey::End => "57424",
                NamedKey::Insert => "57425",
                NamedKey::Delete => "57426",
                _ => return None,
            },
            _ => return None,
        };

        Some(SequenceBase::new(base.into(), SequenceTerminator::Kitty))
    }

    /// Try building from [`NamedKey`] using the kitty keyboard protocol encoding
    /// for functional keys.
    fn try_build_named_kitty(&self, key: &KeyEvent) -> Option<SequenceBase> {
        let named = match key.logical_key {
            Key::Named(named) if self.kitty_seq => named,
            _ => return None,
        };

        let (base, terminator) = match named {
            // F3 in kitty protocol diverges from vivido's terminfo.
            NamedKey::F3 => ("13", SequenceTerminator::Normal('~')),
            NamedKey::F13 => ("57376", SequenceTerminator::Kitty),
            NamedKey::F14 => ("57377", SequenceTerminator::Kitty),
            NamedKey::F15 => ("57378", SequenceTerminator::Kitty),
            NamedKey::F16 => ("57379", SequenceTerminator::Kitty),
            NamedKey::F17 => ("57380", SequenceTerminator::Kitty),
            NamedKey::F18 => ("57381", SequenceTerminator::Kitty),
            NamedKey::F19 => ("57382", SequenceTerminator::Kitty),
            NamedKey::F20 => ("57383", SequenceTerminator::Kitty),
            NamedKey::F21 => ("57384", SequenceTerminator::Kitty),
            NamedKey::F22 => ("57385", SequenceTerminator::Kitty),
            NamedKey::F23 => ("57386", SequenceTerminator::Kitty),
            NamedKey::F24 => ("57387", SequenceTerminator::Kitty),
            NamedKey::F25 => ("57388", SequenceTerminator::Kitty),
            NamedKey::F26 => ("57389", SequenceTerminator::Kitty),
            NamedKey::F27 => ("57390", SequenceTerminator::Kitty),
            NamedKey::F28 => ("57391", SequenceTerminator::Kitty),
            NamedKey::F29 => ("57392", SequenceTerminator::Kitty),
            NamedKey::F30 => ("57393", SequenceTerminator::Kitty),
            NamedKey::F31 => ("57394", SequenceTerminator::Kitty),
            NamedKey::F32 => ("57395", SequenceTerminator::Kitty),
            NamedKey::F33 => ("57396", SequenceTerminator::Kitty),
            NamedKey::F34 => ("57397", SequenceTerminator::Kitty),
            NamedKey::F35 => ("57398", SequenceTerminator::Kitty),
            NamedKey::ScrollLock => ("57359", SequenceTerminator::Kitty),
            NamedKey::PrintScreen => ("57361", SequenceTerminator::Kitty),
            NamedKey::Pause => ("57362", SequenceTerminator::Kitty),
            NamedKey::ContextMenu => ("57363", SequenceTerminator::Kitty),
            NamedKey::MediaPlay => ("57428", SequenceTerminator::Kitty),
            NamedKey::MediaPause => ("57429", SequenceTerminator::Kitty),
            NamedKey::MediaPlayPause => ("57430", SequenceTerminator::Kitty),
            NamedKey::MediaStop => ("57432", SequenceTerminator::Kitty),
            NamedKey::MediaFastForward => ("57433", SequenceTerminator::Kitty),
            NamedKey::MediaRewind => ("57434", SequenceTerminator::Kitty),
            NamedKey::MediaTrackNext => ("57435", SequenceTerminator::Kitty),
            NamedKey::MediaTrackPrevious => ("57436", SequenceTerminator::Kitty),
            NamedKey::MediaRecord => ("57437", SequenceTerminator::Kitty),
            NamedKey::AudioVolumeDown => ("57438", SequenceTerminator::Kitty),
            NamedKey::AudioVolumeUp => ("57439", SequenceTerminator::Kitty),
            NamedKey::AudioVolumeMute => ("57440", SequenceTerminator::Kitty),
            _ => return None,
        };

        Some(SequenceBase::new(base.into(), terminator))
    }

    /// Try building from [`NamedKey`].
    fn try_build_named_normal(
        &self,
        key: &KeyEvent,
        has_associated_text: bool,
    ) -> Option<SequenceBase> {
        let named = match key.logical_key {
            Key::Named(named) => named,
            _ => return None,
        };

        // The default parameter is 1, so we can omit it.
        let one_based =
            if self.modifiers.is_empty() && !self.kitty_event_type && !has_associated_text {
                ""
            } else {
                "1"
            };
        let (base, terminator) = match named {
            NamedKey::PageUp => ("5", SequenceTerminator::Normal('~')),
            NamedKey::PageDown => ("6", SequenceTerminator::Normal('~')),
            NamedKey::Insert => ("2", SequenceTerminator::Normal('~')),
            NamedKey::Delete => ("3", SequenceTerminator::Normal('~')),
            NamedKey::Home => (one_based, SequenceTerminator::Normal('H')),
            NamedKey::End => (one_based, SequenceTerminator::Normal('F')),
            NamedKey::ArrowLeft => (one_based, SequenceTerminator::Normal('D')),
            NamedKey::ArrowRight => (one_based, SequenceTerminator::Normal('C')),
            NamedKey::ArrowUp => (one_based, SequenceTerminator::Normal('A')),
            NamedKey::ArrowDown => (one_based, SequenceTerminator::Normal('B')),
            NamedKey::F1 => (one_based, SequenceTerminator::Normal('P')),
            NamedKey::F2 => (one_based, SequenceTerminator::Normal('Q')),
            NamedKey::F3 => (one_based, SequenceTerminator::Normal('R')),
            NamedKey::F4 => (one_based, SequenceTerminator::Normal('S')),
            NamedKey::F5 => ("15", SequenceTerminator::Normal('~')),
            NamedKey::F6 => ("17", SequenceTerminator::Normal('~')),
            NamedKey::F7 => ("18", SequenceTerminator::Normal('~')),
            NamedKey::F8 => ("19", SequenceTerminator::Normal('~')),
            NamedKey::F9 => ("20", SequenceTerminator::Normal('~')),
            NamedKey::F10 => ("21", SequenceTerminator::Normal('~')),
            NamedKey::F11 => ("23", SequenceTerminator::Normal('~')),
            NamedKey::F12 => ("24", SequenceTerminator::Normal('~')),
            NamedKey::F13 => ("25", SequenceTerminator::Normal('~')),
            NamedKey::F14 => ("26", SequenceTerminator::Normal('~')),
            NamedKey::F15 => ("28", SequenceTerminator::Normal('~')),
            NamedKey::F16 => ("29", SequenceTerminator::Normal('~')),
            NamedKey::F17 => ("31", SequenceTerminator::Normal('~')),
            NamedKey::F18 => ("32", SequenceTerminator::Normal('~')),
            NamedKey::F19 => ("33", SequenceTerminator::Normal('~')),
            NamedKey::F20 => ("34", SequenceTerminator::Normal('~')),
            _ => return None,
        };

        Some(SequenceBase::new(base.into(), terminator))
    }

    /// Try building escape from control characters (e.g. Enter) and modifiers.
    fn try_build_control_char_or_mod(
        &self,
        key: &KeyEvent,
        mods: &mut SequenceModifiers,
    ) -> Option<SequenceBase> {
        if !self.kitty_encode_all && !self.kitty_seq {
            return None;
        }

        let named = match key.logical_key {
            Key::Named(named) => named,
            _ => return None,
        };

        let base = match named {
            NamedKey::Tab => "9",
            NamedKey::Enter => "13",
            NamedKey::Escape => "27",
            NamedKey::Space => "32",
            NamedKey::Backspace => "127",
            _ => "",
        };

        // Fail when the key is not a named control character and the active mode prohibits us
        // from encoding modifier keys.
        if !self.kitty_encode_all && base.is_empty() {
            return None;
        }

        let base = match (named, key.location) {
            (NamedKey::Shift, KeyLocation::Left) => "57441",
            (NamedKey::Control, KeyLocation::Left) => "57442",
            (NamedKey::Alt, KeyLocation::Left) => "57443",
            (NamedKey::Super, KeyLocation::Left) => "57444",
            (NamedKey::Hyper, KeyLocation::Left) => "57445",
            (NamedKey::Meta, KeyLocation::Left) => "57446",
            (NamedKey::Shift, _) => "57447",
            (NamedKey::Control, _) => "57448",
            (NamedKey::Alt, _) => "57449",
            (NamedKey::Super, _) => "57450",
            (NamedKey::Hyper, _) => "57451",
            (NamedKey::Meta, _) => "57452",
            (NamedKey::CapsLock, _) => "57358",
            (NamedKey::NumLock, _) => "57360",
            _ => base,
        };

        // NOTE: Kitty's protocol mandates that the modifier state is applied before
        // key press, however winit sends them after the key press, so for modifiers
        // itself apply the state based on keysyms and not the _actual_ modifiers
        // state, which is how kitty is doing so and what is suggested in such case.
        let press = key.state.is_pressed();
        match named {
            NamedKey::Shift => mods.set(SequenceModifiers::SHIFT, press),
            NamedKey::Control => mods.set(SequenceModifiers::CONTROL, press),
            NamedKey::Alt => mods.set(SequenceModifiers::ALT, press),
            NamedKey::Super => mods.set(SequenceModifiers::SUPER, press),
            _ => (),
        }

        if base.is_empty() {
            None
        } else {
            Some(SequenceBase::new(base.into(), SequenceTerminator::Kitty))
        }
    }
}

pub struct SequenceBase {
    /// The base of the payload, which is the `number` and optionally an alt base from the kitty
    /// spec.
    payload: Cow<'static, str>,
    terminator: SequenceTerminator,
}

impl SequenceBase {
    fn new(payload: Cow<'static, str>, terminator: SequenceTerminator) -> Self {
        Self { payload, terminator }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SequenceTerminator {
    /// The normal key esc sequence terminator defined by xterm/dec.
    Normal(char),
    /// The terminator is for kitty escape sequence.
    Kitty,
}

impl SequenceTerminator {
    fn encode_esc_sequence(self) -> char {
        match self {
            SequenceTerminator::Normal(char) => char,
            SequenceTerminator::Kitty => 'u',
        }
    }
}

bitflags::bitflags! {
    /// The modifiers encoding for escape sequence.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    struct SequenceModifiers : u8 {
        const SHIFT   = 0b0000_0001;
        const ALT     = 0b0000_0010;
        const CONTROL = 0b0000_0100;
        const SUPER   = 0b0000_1000;
        // NOTE: Kitty protocol defines additional modifiers to what is present here, like
        // Capslock, but it's not a modifier as per winit.
    }
}

impl SequenceModifiers {
    /// Get the value which should be passed to escape sequence.
    pub fn encode_esc_sequence(self) -> u8 {
        self.bits() + 1
    }
}

impl From<ModifiersState> for SequenceModifiers {
    fn from(mods: ModifiersState) -> Self {
        let mut modifiers = Self::empty();
        modifiers.set(Self::SHIFT, mods.shift_key());
        modifiers.set(Self::ALT, mods.alt_key());
        modifiers.set(Self::CONTROL, mods.control_key());
        modifiers.set(Self::SUPER, mods.super_key());
        modifiers
    }
}

/// Whether Enter sends CR LF rather than CR (LNM).
fn sends_newline(mode: TermMode) -> bool {
    mode.contains(TermMode::LINE_FEED_NEW_LINE)
}

/// The character a key types on the US layout (PC-101), for keys that type one.
///
/// Kitty's base layout key: it lets an application match `Ctrl+C` by position when the active
/// layout types another script.
fn base_layout_key(key: PhysicalKey) -> Option<char> {
    let PhysicalKey::Code(code) = key else {
        return None;
    };
    Some(match code {
        KeyCode::KeyA => 'a',
        KeyCode::KeyB => 'b',
        KeyCode::KeyC => 'c',
        KeyCode::KeyD => 'd',
        KeyCode::KeyE => 'e',
        KeyCode::KeyF => 'f',
        KeyCode::KeyG => 'g',
        KeyCode::KeyH => 'h',
        KeyCode::KeyI => 'i',
        KeyCode::KeyJ => 'j',
        KeyCode::KeyK => 'k',
        KeyCode::KeyL => 'l',
        KeyCode::KeyM => 'm',
        KeyCode::KeyN => 'n',
        KeyCode::KeyO => 'o',
        KeyCode::KeyP => 'p',
        KeyCode::KeyQ => 'q',
        KeyCode::KeyR => 'r',
        KeyCode::KeyS => 's',
        KeyCode::KeyT => 't',
        KeyCode::KeyU => 'u',
        KeyCode::KeyV => 'v',
        KeyCode::KeyW => 'w',
        KeyCode::KeyX => 'x',
        KeyCode::KeyY => 'y',
        KeyCode::KeyZ => 'z',
        KeyCode::Digit0 => '0',
        KeyCode::Digit1 => '1',
        KeyCode::Digit2 => '2',
        KeyCode::Digit3 => '3',
        KeyCode::Digit4 => '4',
        KeyCode::Digit5 => '5',
        KeyCode::Digit6 => '6',
        KeyCode::Digit7 => '7',
        KeyCode::Digit8 => '8',
        KeyCode::Digit9 => '9',
        KeyCode::Backquote => '`',
        KeyCode::Minus => '-',
        KeyCode::Equal => '=',
        KeyCode::BracketLeft => '[',
        KeyCode::BracketRight => ']',
        KeyCode::Backslash => '\\',
        KeyCode::Semicolon => ';',
        KeyCode::Quote => '\'',
        KeyCode::Comma => ',',
        KeyCode::Period => '.',
        KeyCode::Slash => '/',
        _ => return None,
    })
}

/// Kitty key code field: `key[:[shifted][:base]]`, with the alternates only where they differ.
fn alternate_key_codes(key: u32, shifted: u32, base: Option<char>) -> String {
    let shifted = (shifted != key).then_some(shifted);
    let base = base.map(u32::from).filter(|base| *base != key);
    match (shifted, base) {
        (None, None) => key.to_string(),
        (Some(shifted), None) => format!("{key}:{shifted}"),
        (None, Some(base)) => format!("{key}::{base}"),
        (Some(shifted), Some(base)) => format!("{key}:{shifted}:{base}"),
    }
}

/// Check whether the `text` is `0x7f`, `C0` or `C1` control code.
fn is_control_character(text: &str) -> bool {
    // 0x7f (DEL) is included here since it has a dedicated control code (`^?`) which generally
    // does not match the reported text (`^H`), despite not technically being part of C0 or C1.
    let codepoint = text.bytes().next().unwrap();
    text.len() == 1 && (codepoint < 0x20 || (0x7f..=0x9f).contains(&codepoint))
}

/// Encode a protocol-neutral IPC key for the current terminal keyboard modes.
#[cfg(any(unix, windows))]
/// The key a binding is matched against.
///
/// We don't want the key without modifier, because it means something else most of the time.
/// However what we want is to manually lowercase the character to account for both small and
/// capital letters on regular characters at the same time.
fn binding_logical_key(key: &KeyEvent, mods: ModifiersState) -> Key {
    if let Key::Character(ch) = key.logical_key.as_ref() {
        // Match `Alt` bindings without `Alt` being applied, otherwise they use the
        // composed chars, which are not intuitive to bind.
        //
        // On Windows, the `Ctrl + Alt` mangles `logical_key` to unidentified values, thus
        // preventing them from being used in bindings
        //
        // For more see https://github.com/rust-windowing/winit/issues/2945.
        if (cfg!(target_os = "macos") || (cfg!(windows) && mods.control_key())) && mods.alt_key() {
            key.key_without_modifiers()
        } else {
            Key::Character(ch.to_lowercase().into())
        }
    } else {
        key.logical_key.clone()
    }
}

/// What one key press does to the open command palette.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PaletteCommand {
    Close,
    Run,
    Move(isize),
    Page(bool),
    Backspace,
    DeleteWord,
    Clear,
    /// Add the key's text to the query.
    Insert,
    Ignore,
}

/// Decide what a key press does while the command palette is open.
///
/// `toggles` is whether the key is bound to `ToggleCommandPalette`, which closes it again. The
/// editing keys follow the search bar's: `Ctrl+U` clears, `Ctrl+W` deletes a word, `Ctrl+P` and
/// `Ctrl+N` move like the arrows, and `Ctrl+C` cancels. Other `Control` or `Super` chords are
/// ignored; `Ctrl+Alt` is AltGr on Windows and still types.
fn palette_command(key: &Key, text: &str, mods: ModifiersState, toggles: bool) -> PaletteCommand {
    if toggles {
        return PaletteCommand::Close;
    }
    let control = mods.control_key() && !mods.alt_key();
    match key {
        Key::Named(NamedKey::Escape) => PaletteCommand::Close,
        Key::Named(NamedKey::Enter) => PaletteCommand::Run,
        Key::Named(NamedKey::ArrowUp) => PaletteCommand::Move(-1),
        Key::Named(NamedKey::ArrowDown) => PaletteCommand::Move(1),
        Key::Named(NamedKey::Tab) if mods.shift_key() => PaletteCommand::Move(-1),
        Key::Named(NamedKey::Tab) => PaletteCommand::Move(1),
        Key::Named(NamedKey::PageUp) => PaletteCommand::Page(false),
        Key::Named(NamedKey::PageDown) => PaletteCommand::Page(true),
        Key::Named(NamedKey::Backspace) if control || mods.alt_key() => PaletteCommand::DeleteWord,
        Key::Named(NamedKey::Backspace) => PaletteCommand::Backspace,
        Key::Character(character) if control => match character.to_lowercase().as_str() {
            "c" | "g" => PaletteCommand::Close,
            "p" | "k" => PaletteCommand::Move(-1),
            "n" | "j" => PaletteCommand::Move(1),
            "u" => PaletteCommand::Clear,
            "w" => PaletteCommand::DeleteWord,
            _ => PaletteCommand::Ignore,
        },
        _ if mods.super_key() || control || text.is_empty() => PaletteCommand::Ignore,
        _ => PaletteCommand::Insert,
    }
}

/// Validates a bounded hosted key name without delivering input or changing state.
///
/// Uses the same logical-key parser as native UI automation. Literal control
/// characters are excluded; use their named key forms instead.
/// The 128-byte ceiling matches the embedding input queue's key-name bound.
pub fn is_supported_host_key(key: &str) -> bool {
    key.len() <= 128 && !key.chars().any(char::is_control) && ipc_logical_key(key).is_ok()
}

pub fn encode_ipc_key_event(
    key: &str,
    modifiers: &[String],
    mode: TermMode,
    repeated: bool,
) -> Result<Vec<u8>, crate::polling::ipc::IpcError> {
    let mods = ipc_modifiers(modifiers)?;
    let modifier_parameter = mods.bits() + 1;
    let kitty = mode.intersects(
        TermMode::REPORT_ALL_KEYS_AS_ESC
            | TermMode::DISAMBIGUATE_ESC_CODES
            | TermMode::REPORT_EVENT_TYPES,
    );

    let character = {
        let mut chars = key.chars();
        match (chars.next(), chars.next()) {
            (Some(character), None) => Some(character),
            _ => None,
        }
    };
    if let Some(mut character) = character {
        if mods.contains(SequenceModifiers::CONTROL) {
            character = character.to_ascii_lowercase();
            let control = match character {
                '@' | ' ' => Some(0),
                'a'..='z' => Some(character as u8 - b'a' + 1),
                '[' => Some(27),
                '\\' => Some(28),
                ']' => Some(29),
                '^' => Some(30),
                '_' | '?' => Some(31),
                _ => None,
            };
            if let Some(control) = control
                && !kitty
            {
                let mut bytes = Vec::with_capacity(2);
                if mods.contains(SequenceModifiers::ALT) {
                    bytes.push(b'\x1b');
                }
                bytes.push(control);
                return Ok(bytes);
            }
        }
        if kitty && (!mods.is_empty() || mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC)) {
            let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
            return Ok(format!("\x1b[{};{modifiers}u", u32::from(character)).into_bytes());
        }
        let mut bytes = Vec::with_capacity(character.len_utf8() + 1);
        if mods.contains(SequenceModifiers::ALT) {
            bytes.push(b'\x1b');
        }
        let mut encoded = [0; 4];
        bytes.extend_from_slice(character.encode_utf8(&mut encoded).as_bytes());
        return Ok(bytes);
    }

    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    let control = match normalized.as_str() {
        "enter" | "return" => Some((13, b'\r')),
        "escape" | "esc" => Some((27, b'\x1b')),
        "tab" => Some((9, b'\t')),
        "backspace" => Some((127, b'\x7f')),
        _ => None,
    };
    if let Some((codepoint, byte)) = control {
        let disambiguate = mode.contains(TermMode::REPORT_ALL_KEYS_AS_ESC)
            || (mode.contains(TermMode::DISAMBIGUATE_ESC_CODES) && !mods.is_empty());
        if kitty && (disambiguate || repeated) {
            let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
            return Ok(format!("\x1b[{codepoint};{modifiers}u").into_bytes());
        }
        if normalized == "tab" && mods.contains(SequenceModifiers::SHIFT) {
            let mut bytes = Vec::with_capacity(4);
            if mods.contains(SequenceModifiers::ALT) {
                bytes.push(b'\x1b');
            }
            bytes.extend_from_slice(b"\x1b[Z");
            return Ok(bytes);
        }
        let mut bytes = Vec::with_capacity(2);
        if mods.contains(SequenceModifiers::ALT) {
            bytes.push(b'\x1b');
        }
        bytes.push(byte);
        if byte == b'\r' && sends_newline(mode) {
            bytes.push(b'\n');
        }
        return Ok(bytes);
    }

    let cursor_final = match normalized.as_str() {
        "arrowup" | "up" => Some('A'),
        "arrowdown" | "down" => Some('B'),
        "arrowright" | "right" => Some('C'),
        "arrowleft" | "left" => Some('D'),
        "home" => Some('H'),
        "end" => Some('F'),
        _ => None,
    };
    if let Some(final_byte) = cursor_final {
        if repeated && mode.contains(TermMode::REPORT_EVENT_TYPES) {
            let modifiers = kitty_modifiers(modifier_parameter, mode, true);
            return Ok(format!("\x1b[1;{modifiers}{final_byte}").into_bytes());
        }
        if mods.is_empty() {
            let introducer = if mode.contains(TermMode::APP_CURSOR) { "\x1bO" } else { "\x1b[" };
            return Ok(format!("{introducer}{final_byte}").into_bytes());
        }
        return Ok(format!("\x1b[1;{modifier_parameter}{final_byte}").into_bytes());
    }

    let tilde_code = match normalized.as_str() {
        "insert" => Some(2),
        "delete" | "del" => Some(3),
        "pageup" => Some(5),
        "pagedown" => Some(6),
        _ => None,
    };
    if let Some(code) = tilde_code {
        let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
        return if mods.is_empty() {
            if repeated && mode.contains(TermMode::REPORT_EVENT_TYPES) {
                Ok(format!("\x1b[{code};{modifiers}~").into_bytes())
            } else {
                Ok(format!("\x1b[{code}~").into_bytes())
            }
        } else {
            Ok(format!("\x1b[{code};{modifiers}~").into_bytes())
        };
    }

    if let Some(number) = normalized.strip_prefix('f').and_then(|number| number.parse::<u8>().ok())
        && (1..=35).contains(&number)
    {
        if number <= 4 {
            let final_byte = char::from(b'P' + number - 1);
            let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
            return if mods.is_empty() {
                if repeated && mode.contains(TermMode::REPORT_EVENT_TYPES) {
                    Ok(format!("\x1b[1;{modifiers}{final_byte}").into_bytes())
                } else {
                    Ok(format!("\x1bO{final_byte}").into_bytes())
                }
            } else {
                Ok(format!("\x1b[1;{modifiers}{final_byte}").into_bytes())
            };
        }
        let normal_codes = [15, 17, 18, 19, 20, 21, 23, 24, 25, 26, 28, 29, 31, 32, 33, 34];
        if number <= 20 {
            let code = normal_codes[usize::from(number - 5)];
            let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
            return if mods.is_empty() {
                if repeated && mode.contains(TermMode::REPORT_EVENT_TYPES) {
                    Ok(format!("\x1b[{code};{modifiers}~").into_bytes())
                } else {
                    Ok(format!("\x1b[{code}~").into_bytes())
                }
            } else {
                Ok(format!("\x1b[{code};{modifiers}~").into_bytes())
            };
        }
        if kitty {
            let code = 57375 + u32::from(number - 12);
            let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
            return Ok(format!("\x1b[{code};{modifiers}u").into_bytes());
        }
        let code = 42 + u32::from(number - 21);
        return if mods.is_empty() {
            Ok(format!("\x1b[{code}~").into_bytes())
        } else {
            Ok(format!("\x1b[{code};{modifier_parameter}~").into_bytes())
        };
    }

    let keypad = match normalized.as_str() {
        "keypad0" => Some((57399, b'0', 'p')),
        "keypad1" => Some((57400, b'1', 'q')),
        "keypad2" => Some((57401, b'2', 'r')),
        "keypad3" => Some((57402, b'3', 's')),
        "keypad4" => Some((57403, b'4', 't')),
        "keypad5" => Some((57404, b'5', 'u')),
        "keypad6" => Some((57405, b'6', 'v')),
        "keypad7" => Some((57406, b'7', 'w')),
        "keypad8" => Some((57407, b'8', 'x')),
        "keypad9" => Some((57408, b'9', 'y')),
        "keypaddecimal" => Some((57409, b'.', 'n')),
        "keypaddivide" => Some((57410, b'/', 'o')),
        "keypadmultiply" => Some((57411, b'*', 'j')),
        "keypadsubtract" => Some((57412, b'-', 'm')),
        "keypadadd" => Some((57413, b'+', 'k')),
        "keypadenter" => Some((57414, b'\r', 'M')),
        "keypadequal" => Some((57415, b'=', 'X')),
        _ => None,
    };
    if let Some((code, literal, application_final)) = keypad {
        if kitty {
            let modifiers = kitty_modifiers(modifier_parameter, mode, repeated);
            return Ok(format!("\x1b[{code};{modifiers}u").into_bytes());
        }
        if mode.contains(TermMode::APP_KEYPAD) {
            return if mods.is_empty() {
                Ok(format!("\x1bO{application_final}").into_bytes())
            } else {
                Ok(format!("\x1b[1;{modifier_parameter}{application_final}").into_bytes())
            };
        }
        let mut bytes = Vec::with_capacity(2);
        if mods.contains(SequenceModifiers::ALT) {
            bytes.push(b'\x1b');
        }
        bytes.push(literal);
        if literal == b'\r' && sends_newline(mode) {
            bytes.push(b'\n');
        }
        return Ok(bytes);
    }

    Err(crate::polling::ipc::IpcError::new("invalid_params", format!("unknown key {key:?}")))
}

#[cfg(any(unix, windows))]
fn kitty_modifiers(modifier_parameter: u8, mode: TermMode, repeated: bool) -> String {
    if repeated && mode.contains(TermMode::REPORT_EVENT_TYPES) {
        format!("{modifier_parameter}:2")
    } else {
        modifier_parameter.to_string()
    }
}

#[cfg(any(unix, windows))]
fn ipc_modifiers(modifiers: &[String]) -> Result<SequenceModifiers, crate::polling::ipc::IpcError> {
    let mut result = SequenceModifiers::empty();
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "shift" => result.insert(SequenceModifiers::SHIFT),
            "alt" | "option" => result.insert(SequenceModifiers::ALT),
            "ctrl" | "control" => result.insert(SequenceModifiers::CONTROL),
            "super" | "command" | "cmd" => result.insert(SequenceModifiers::SUPER),
            _ => {
                return Err(crate::polling::ipc::IpcError::new(
                    "invalid_params",
                    format!("unknown modifier {modifier:?}"),
                ));
            },
        }
    }
    Ok(result)
}

#[cfg(any(unix, windows))]
pub fn ipc_modifier_state(
    modifiers: &[String],
) -> Result<ModifiersState, crate::polling::ipc::IpcError> {
    let mut result = ModifiersState::empty();
    for modifier in modifiers {
        match modifier.to_ascii_lowercase().as_str() {
            "shift" => result.insert(ModifiersState::SHIFT),
            "alt" | "option" => result.insert(ModifiersState::ALT),
            "ctrl" | "control" => result.insert(ModifiersState::CONTROL),
            "super" | "command" | "cmd" => result.insert(ModifiersState::SUPER),
            _ => {
                return Err(crate::polling::ipc::IpcError::new(
                    "invalid_params",
                    format!("unknown modifier {modifier:?}"),
                ));
            },
        }
    }
    Ok(result)
}

#[cfg(any(unix, windows))]
fn ipc_logical_key(key: &str) -> Result<(Key, KeyLocation), crate::polling::ipc::IpcError> {
    let mut characters = key.chars();
    if let (Some(character), None) = (characters.next(), characters.next()) {
        return Ok((Key::Character(character.to_string().into()), KeyLocation::Standard));
    }

    let normalized = key.to_ascii_lowercase().replace(['-', '_'], "");
    let named = match normalized.as_str() {
        "enter" | "return" | "keypadenter" => NamedKey::Enter,
        "escape" | "esc" => NamedKey::Escape,
        "tab" => NamedKey::Tab,
        "backspace" => NamedKey::Backspace,
        "arrowup" | "up" => NamedKey::ArrowUp,
        "arrowdown" | "down" => NamedKey::ArrowDown,
        "arrowleft" | "left" => NamedKey::ArrowLeft,
        "arrowright" | "right" => NamedKey::ArrowRight,
        "home" => NamedKey::Home,
        "end" => NamedKey::End,
        "insert" => NamedKey::Insert,
        "delete" | "del" => NamedKey::Delete,
        "pageup" => NamedKey::PageUp,
        "pagedown" => NamedKey::PageDown,
        "f1" => NamedKey::F1,
        "f2" => NamedKey::F2,
        "f3" => NamedKey::F3,
        "f4" => NamedKey::F4,
        "f5" => NamedKey::F5,
        "f6" => NamedKey::F6,
        "f7" => NamedKey::F7,
        "f8" => NamedKey::F8,
        "f9" => NamedKey::F9,
        "f10" => NamedKey::F10,
        "f11" => NamedKey::F11,
        "f12" => NamedKey::F12,
        "f13" => NamedKey::F13,
        "f14" => NamedKey::F14,
        "f15" => NamedKey::F15,
        "f16" => NamedKey::F16,
        "f17" => NamedKey::F17,
        "f18" => NamedKey::F18,
        "f19" => NamedKey::F19,
        "f20" => NamedKey::F20,
        "f21" => NamedKey::F21,
        "f22" => NamedKey::F22,
        "f23" => NamedKey::F23,
        "f24" => NamedKey::F24,
        "f25" => NamedKey::F25,
        "f26" => NamedKey::F26,
        "f27" => NamedKey::F27,
        "f28" => NamedKey::F28,
        "f29" => NamedKey::F29,
        "f30" => NamedKey::F30,
        "f31" => NamedKey::F31,
        "f32" => NamedKey::F32,
        "f33" => NamedKey::F33,
        "f34" => NamedKey::F34,
        "f35" => NamedKey::F35,
        _ if normalized.starts_with("keypad") => {
            let character = match normalized.strip_prefix("keypad").unwrap_or_default() {
                "0" => "0",
                "1" => "1",
                "2" => "2",
                "3" => "3",
                "4" => "4",
                "5" => "5",
                "6" => "6",
                "7" => "7",
                "8" => "8",
                "9" => "9",
                "decimal" => ".",
                "divide" => "/",
                "multiply" => "*",
                "subtract" => "-",
                "add" => "+",
                "equal" => "=",
                _ => {
                    return Err(crate::polling::ipc::IpcError::new(
                        "invalid_params",
                        format!("unknown key {key:?}"),
                    ));
                },
            };
            return Ok((Key::Character(character.into()), KeyLocation::Numpad));
        },
        _ => {
            return Err(crate::polling::ipc::IpcError::new(
                "invalid_params",
                format!("unknown key {key:?}"),
            ));
        },
    };
    let location =
        if normalized.starts_with("keypad") { KeyLocation::Numpad } else { KeyLocation::Standard };
    Ok((Key::Named(named), location))
}

#[cfg(all(test, any(unix, windows)))]
mod ipc_tests {
    use winit::keyboard::{Key, ModifiersState, NamedKey};

    use super::{
        PaletteCommand, alternate_key_codes, base_layout_key, encode_ipc_key_event, ipc_hid_usage,
        palette_command,
    };
    use crate::terminal::term::TermMode;

    #[test]
    fn enter_sends_a_line_feed_too_in_newline_mode() {
        let key = |name, mode| encode_ipc_key_event(name, &[], mode, false).unwrap();
        let newline = TermMode::LINE_FEED_NEW_LINE;
        assert_eq!(key("Enter", TermMode::empty()), b"\r");
        assert_eq!(key("Enter", newline), b"\r\n");
        assert_eq!(key("KeypadEnter", newline), b"\r\n");
        assert_eq!(key("Tab", newline), b"\t");
        // The Kitty protocol names the key, so the mode has nothing to add.
        assert_eq!(key("Enter", newline | TermMode::REPORT_ALL_KEYS_AS_ESC), b"\x1b[13;1u");
    }

    #[test]
    fn alternate_keys_appear_only_where_they_differ() {
        let codes = |key, shifted, base| alternate_key_codes(key as u32, shifted as u32, base);
        assert_eq!(codes('c', 'c', Some('c')), "99");
        assert_eq!(codes('c', 'C', Some('c')), "99:67");
        assert_eq!(codes('с', 'с', Some('c')), "1089::99");
        assert_eq!(codes('с', 'С', Some('c')), "1089:1057:99");
        assert_eq!(codes('é', 'é', None), "233");
    }

    #[test]
    fn base_layout_keys_come_from_the_physical_position() {
        use winit::keyboard::{KeyCode, NativeKeyCode, PhysicalKey};
        assert_eq!(base_layout_key(PhysicalKey::Code(KeyCode::KeyC)), Some('c'));
        assert_eq!(base_layout_key(PhysicalKey::Code(KeyCode::Semicolon)), Some(';'));
        assert_eq!(base_layout_key(PhysicalKey::Code(KeyCode::Enter)), None);
        assert_eq!(base_layout_key(PhysicalKey::Unidentified(NativeKeyCode::Unidentified)), None);
    }

    #[test]
    fn hosted_key_validation_reuses_native_names_without_accepting_raw_controls() {
        for key in ["enter", "ArrowUp", "keypad7", "F24", "a", "🦇"] {
            assert!(super::is_supported_host_key(key), "{key}");
        }
        for key in ["", "not-a-key", "\n", "\0"] {
            assert!(!super::is_supported_host_key(key));
        }
        assert!(!super::is_supported_host_key(&"a".repeat(129)));
    }

    fn encode_ipc_key(
        key: &str,
        modifiers: &[String],
        mode: TermMode,
    ) -> Result<Vec<u8>, crate::polling::ipc::IpcError> {
        encode_ipc_key_event(key, modifiers, mode, false)
    }

    #[test]
    fn encodes_application_cursor_and_keypad_modes() {
        assert_eq!(encode_ipc_key("ArrowUp", &[], TermMode::APP_CURSOR).unwrap(), b"\x1bOA");
        assert_eq!(encode_ipc_key("Keypad7", &[], TermMode::APP_KEYPAD).unwrap(), b"\x1bOw");
        assert_eq!(encode_ipc_key("Keypad7", &[], TermMode::empty()).unwrap(), b"7");
    }

    #[test]
    fn encodes_shift_tab_and_high_function_keys() {
        assert_eq!(
            encode_ipc_key("Tab", &[String::from("Shift")], TermMode::empty()).unwrap(),
            b"\x1b[Z"
        );
        assert_eq!(encode_ipc_key("F35", &[], TermMode::empty()).unwrap(), b"\x1b[56~");
    }

    #[test]
    fn encodes_control_unicode_and_kitty_keys() {
        assert_eq!(
            encode_ipc_key("c", &[String::from("Ctrl")], TermMode::empty()).unwrap(),
            b"\x03"
        );
        assert_eq!(encode_ipc_key("界", &[], TermMode::empty()).unwrap(), "界".as_bytes());
        assert_eq!(
            encode_ipc_key("F21", &[], TermMode::REPORT_ALL_KEYS_AS_ESC).unwrap(),
            b"\x1b[57384;1u"
        );
        assert_eq!(
            encode_ipc_key_event("F5", &[], TermMode::REPORT_EVENT_TYPES, true).unwrap(),
            b"\x1b[15;1:2~"
        );
    }

    #[test]
    fn palette_keys_edit_move_run_and_close() {
        let none = ModifiersState::empty();
        let ctrl = ModifiersState::CONTROL;
        let named = |key| Key::Named(key);
        let character = |text: &str| Key::Character(text.into());
        let command = |key: &Key, text, mods| palette_command(key, text, mods, false);

        assert_eq!(command(&character("f"), "f", none), PaletteCommand::Insert);
        assert_eq!(command(&character("F"), "F", ModifiersState::SHIFT), PaletteCommand::Insert);
        assert_eq!(command(&named(NamedKey::Space), " ", none), PaletteCommand::Insert);
        assert_eq!(command(&named(NamedKey::Enter), "\r", none), PaletteCommand::Run);
        assert_eq!(command(&named(NamedKey::Escape), "\u{1b}", none), PaletteCommand::Close);
        assert_eq!(command(&named(NamedKey::ArrowDown), "", none), PaletteCommand::Move(1));
        assert_eq!(
            command(&named(NamedKey::Tab), "", ModifiersState::SHIFT),
            PaletteCommand::Move(-1)
        );
        assert_eq!(command(&named(NamedKey::PageDown), "", none), PaletteCommand::Page(true));
        assert_eq!(command(&named(NamedKey::Backspace), "\u{8}", none), PaletteCommand::Backspace);
        assert_eq!(command(&named(NamedKey::Backspace), "", ctrl), PaletteCommand::DeleteWord);

        // The search bar's editing chords, whether the key reports text or a control code.
        assert_eq!(command(&character("u"), "\u{15}", ctrl), PaletteCommand::Clear);
        assert_eq!(command(&character("w"), "w", ctrl), PaletteCommand::DeleteWord);
        assert_eq!(command(&character("p"), "\u{10}", ctrl), PaletteCommand::Move(-1));
        assert_eq!(command(&character("n"), "n", ctrl), PaletteCommand::Move(1));
        assert_eq!(command(&character("c"), "\u{3}", ctrl), PaletteCommand::Close);
        assert_eq!(command(&character("v"), "v", ctrl), PaletteCommand::Ignore);
        assert_eq!(command(&character("a"), "a", ModifiersState::SUPER), PaletteCommand::Ignore);
        // `Ctrl+Alt` is AltGr on Windows; what it types belongs in the query.
        assert_eq!(
            command(&character("@"), "@", ctrl | ModifiersState::ALT),
            PaletteCommand::Insert
        );
        assert_eq!(command(&named(NamedKey::F5), "", none), PaletteCommand::Ignore);

        // The key bound to the palette closes it, whatever else it would do.
        assert_eq!(
            palette_command(&character("p"), "P", ctrl | ModifiersState::SHIFT, true),
            PaletteCommand::Close
        );
    }

    #[test]
    fn automation_keys_use_usb_hid_usages() {
        assert_eq!(ipc_hid_usage("a"), 4);
        assert_eq!(ipc_hid_usage("1"), 30);
        assert_eq!(ipc_hid_usage("Escape"), 41);
        assert_eq!(ipc_hid_usage("ArrowRight"), 79);
        assert_eq!(ipc_hid_usage("F12"), 69);
        assert_eq!(ipc_hid_usage("F24"), 115);
        assert_eq!(ipc_hid_usage("界"), 0);
    }
}
