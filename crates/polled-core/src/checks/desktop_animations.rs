// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{RegHive, SystemEnv};

const WINDOW_METRICS_SUBKEY: &str = r"Control Panel\Desktop\WindowMetrics";
const DESKTOP_SUBKEY: &str = r"Control Panel\Desktop";
const MIN_ANIMATE_VAL: &str = "MinAnimate";
const MENU_SHOW_DELAY_VAL: &str = "MenuShowDelay";

/// Optional reversible tweak disabling DWM window minimize/maximize animations (`MinAnimate="0"`)
/// and desktop menu open delay (`MenuShowDelay="0"`) under HKCU for snappier alt-tab transitions.
pub struct DesktopAnimationsCheck;

impl HealthCheck for DesktopAnimationsCheck {
    fn id(&self) -> &str {
        "desktop_animations"
    }

    fn name(&self) -> &str {
        "Disable Window Minimize & Menu Animations"
    }

    fn is_optional_tweak(&self) -> bool {
        true
    }

    fn requires_relogin(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let min_animate =
            env.reg_get_string(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL)?;
        let menu_delay = env.reg_get_string(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL)?;

        let min_off = min_animate.as_deref().map(str::trim) == Some("0");
        let menu_zero = menu_delay.as_deref().map(str::trim) == Some("0");
        let applied = min_off && menu_zero;

        let min_label = match min_animate.as_deref().map(str::trim) {
            Some("0") => "Off".to_string(),
            Some("1") => "On".to_string(),
            Some(other) => other.to_string(),
            None => "On (default)".to_string(),
        };
        let menu_label = match menu_delay.as_deref().map(str::trim) {
            Some(ms) => format!("{ms} ms"),
            None => "400 ms (default)".to_string(),
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value: format!("MinAnimate {min_label} · MenuShowDelay {menu_label}"),
            recommended_value: "MinAnimate Off (0) · MenuShowDelay 0 ms".to_string(),
            reason: "Removes DWM window minimize/maximize animation lag and the 400 ms desktop menu delay for faster alt-tabbing between games and desktop apps. Takes full effect after sign-out/re-login. Optional tweak—no admin required, fully reversible."
                .to_string(),
            severity: if applied {
                Severity::Ok
            } else {
                Severity::Info
            },
            can_fix: true,
            is_optional_tweak: true,
            requires_elevation: false,
            elevation_reason: None,
            requires_relogin: true,
            requires_reboot: false,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        Ok(SavedValue::DesktopAnimations {
            min_animate: env.reg_get_string(
                RegHive::Hkcu,
                WINDOW_METRICS_SUBKEY,
                MIN_ANIMATE_VAL,
            )?,
            menu_show_delay: env.reg_get_string(
                RegHive::Hkcu,
                DESKTOP_SUBKEY,
                MENU_SHOW_DELAY_VAL,
            )?,
        })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        env.reg_set_string(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL, "0")?;
        env.reg_set_string(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL, "0")?;
        Ok(())
    }

    fn undo(&self, env: &dyn SystemEnv, saved: &SavedValue) -> Result<()> {
        let SavedValue::DesktopAnimations {
            min_animate,
            menu_show_delay,
        } = saved
        else {
            return Err(PolledError::InvalidSnapshot {
                check_id: self.id().to_string(),
                detail: "Expected SavedValue::DesktopAnimations".to_string(),
            });
        };

        match min_animate {
            Some(v) => {
                env.reg_set_string(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL, v)?
            }
            None => env.reg_delete_value(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL)?,
        }
        match menu_show_delay {
            Some(v) => env.reg_set_string(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL, v)?,
            None => env.reg_delete_value(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL)?,
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::mock::MockEnv;

    #[test]
    fn disables_desktop_animations_and_restores_exact_original_values() {
        let env = MockEnv::new();
        env.reg_set_string(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL, "1")
            .unwrap();
        env.reg_set_string(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL, "400")
            .unwrap();

        let check = DesktopAnimationsCheck;
        assert!(check.is_optional_tweak());
        assert!(!check.requires_elevation());
        assert!(check.requires_relogin());
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);

        let saved = check.capture_state(&env).unwrap();
        check.apply_fix(&env).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Ok);
        assert_eq!(
            env.reg_get_string(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL)
                .unwrap()
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            env.reg_get_string(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL)
                .unwrap()
                .as_deref(),
            Some("0")
        );

        check.undo(&env, &saved).unwrap();
        assert_eq!(check.scan(&env).unwrap().severity, Severity::Info);
        assert_eq!(
            env.reg_get_string(RegHive::Hkcu, WINDOW_METRICS_SUBKEY, MIN_ANIMATE_VAL)
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            env.reg_get_string(RegHive::Hkcu, DESKTOP_SUBKEY, MENU_SHOW_DELAY_VAL)
                .unwrap()
                .as_deref(),
            Some("400")
        );
    }
}
