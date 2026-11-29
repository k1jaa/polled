// Polled - Windows input health check & per-game peripheral profiles
// Copyright (C) 2026 k1jaa
// SPDX-License-Identifier: AGPL-3.0-or-later

use crate::checks::{CheckReport, HealthCheck, SavedValue, Severity};
use crate::error::{PolledError, Result};
use crate::win::{NicRegValue, RegHive, SystemEnv};

/// Reversible opt-in audit and fixer for active NIC driver power-saving properties
/// (EEE, Green Ethernet / GigaLite, NIC Power Saving) under `HKLM\...\Class\{4d36e972-...}`.
///
/// Never restarts or resets your live network adapter — writes `"0"` / `0` to active
/// power-saving driver properties only (takes effect cleanly on next reboot, leaving
/// informational `*InterruptModeration` untouched). Fully snapshotted for 1-click Undo.
pub struct NetworkNicPowerCheck;

impl HealthCheck for NetworkNicPowerCheck {
    fn id(&self) -> &str {
        "network_nic_power"
    }

    fn name(&self) -> &str {
        "NIC Power Saving & Interrupt Moderation"
    }

    fn can_fix(&self) -> bool {
        true
    }

    fn is_optional_tweak(&self) -> bool {
        true
    }

    fn requires_elevation(&self) -> bool {
        true
    }

    fn elevation_reason(&self) -> Option<&str> {
        Some("Disabling NIC EEE / Green Ethernet / Power Saving writes to your primary adapter's driver key under HKLM\\SYSTEM\\CurrentControlSet\\Control\\Class\\{4d36e972-...} without restarting the live adapter (reboot required; fully reversible via Undo).")
    }

    fn requires_reboot(&self) -> bool {
        true
    }

    fn scan(&self, env: &dyn SystemEnv) -> Result<CheckReport> {
        let adapters = env.list_network_adapters()?;
        let Some(primary) = adapters.iter().find(|a| a.is_primary).or(adapters.first()) else {
            return Ok(CheckReport {
                id: self.id().to_string(),
                name: self.name().to_string(),
                current_value: "No active physical network adapter detected".to_string(),
                recommended_value: "EEE, Green Ethernet & NIC Power Saving disabled".to_string(),
                reason: "Connect to a network adapter to inspect NIC driver latency properties."
                    .to_string(),
                severity: Severity::Info,
                can_fix: false,
                is_optional_tweak: true,
                requires_elevation: true,
                elevation_reason: self.elevation_reason().map(str::to_string),
                requires_relogin: false,
                requires_reboot: true,
            });
        };

        if primary.latency_flags.is_empty() {
            return Ok(CheckReport {
                id: self.id().to_string(),
                name: self.name().to_string(),
                current_value: format!("{} — Clean (no EEE/power-saving flags)", primary.description),
                recommended_value: "EEE, Green Ethernet & NIC Power Saving disabled".to_string(),
                reason: "No active Energy-Efficient Ethernet, Green Ethernet, or interrupt-moderation flags were found on your primary NIC driver."
                    .to_string(),
                severity: Severity::Ok,
                can_fix: false,
                is_optional_tweak: true,
                requires_elevation: true,
                elevation_reason: self.elevation_reason().map(str::to_string),
                requires_relogin: false,
                requires_reboot: true,
            });
        }

        let has_power_saving = primary
            .latency_flags
            .iter()
            .any(|f| !f.eq_ignore_ascii_case("Interrupt Moderation"));
        let fixable_power = has_power_saving
            && !primary.driver_reg_path.is_empty()
            && !primary.power_flag_entries.is_empty();

        let (severity, reason, can_fix_now) = if has_power_saving {
            (
                Severity::Warn,
                format!(
                    "NIC power-saving features (EEE / Green Ethernet / Power Saving) can put your Ethernet PHY into low-power sleep between packets, adding 1–5 ms wake jitter or brief disconnects on {}. Apply clears these driver flags in the registry without restarting your live connection (takes effect on reboot; fully reversible via Undo).",
                    primary.description
                ),
                fixable_power,
            )
        } else {
            (
                Severity::Info,
                format!(
                    "Interrupt Moderation coalesces small incoming packets to save CPU at gigabit speeds, adding ~0.2–0.5 ms of latency (left untouched by Polled to avoid unexpected CPU load on high-speed downloads). You can optionally disable it in Device Manager -> Network adapters -> {} -> Properties -> Advanced.",
                    primary.description
                ),
                false,
            )
        };

        Ok(CheckReport {
            id: self.id().to_string(),
            name: self.name().to_string(),
            current_value: format!(
                "{} — Active: {}",
                primary.description,
                primary.latency_flags.join(", ")
            ),
            recommended_value: "EEE, Green Ethernet & Power Saving Off".to_string(),
            reason,
            severity,
            can_fix: can_fix_now,
            is_optional_tweak: true,
            requires_elevation: true,
            elevation_reason: self.elevation_reason().map(str::to_string),
            requires_relogin: false,
            requires_reboot: true,
        })
    }

    fn capture_state(&self, env: &dyn SystemEnv) -> Result<SavedValue> {
        let adapters = env.list_network_adapters()?;
        let Some(primary) = adapters.iter().find(|a| a.is_primary).or(adapters.first()) else {
            return Ok(SavedValue::NicPowerFlags {
                reg_subkey: String::new(),
                entries: Vec::new(),
            });
        };

        let mut entries = Vec::with_capacity(primary.power_flag_entries.len());
        if !primary.driver_reg_path.is_empty() {
            for (val_name, detected) in &primary.power_flag_entries {
                let exact = match detected {
                    NicRegValue::String(_) => env
                        .reg_get_string(RegHive::Hklm, &primary.driver_reg_path, val_name)?
                        .map(NicRegValue::String)
                        .or_else(|| Some(detected.clone())),
                    NicRegValue::Dword(_) => env
                        .reg_get_dword(RegHive::Hklm, &primary.driver_reg_path, val_name)?
                        .map(NicRegValue::Dword)
                        .or_else(|| Some(detected.clone())),
                };
                entries.push((val_name.clone(), exact));
            }
        }

        Ok(SavedValue::NicPowerFlags {
            reg_subkey: primary.driver_reg_path.clone(),
            entries,
        })
    }

    fn apply_fix(&self, env: &dyn SystemEnv) -> Result<()> {
        let adapters = env.list_network_adapters()?;
        let Some(primary) = adapters.iter().find(|a| a.is_primary).or(adapters.first()) else {
            return Ok(());
        };
        if primary.driver_reg_path.is_empty() {
            return Ok(());
        }

        for (val_name, detected) in &primary.power_flag_entries {
            match detected {
                NicRegValue::String(_) => {
                    env.reg_set_string(RegHive::Hklm, &primary.driver_reg_path, val_name, "0")?;
                }
                NicRegValue::Dword(_) => {
                    env.reg_set_dword(RegHive::Hklm, &primary.driver_reg_path, val_name, 0)?;
                }
            }
        }
        Ok(())
    }

    fn undo(&self, env: &dyn SystemEnv, saved: &SavedValue) -> Result<()> {
        let SavedValue::NicPowerFlags {
            reg_subkey,
            entries,
        } = saved
        else {
            return Err(PolledError::InvalidSnapshot {
                check_id: self.id().to_string(),
                detail: "Expected SavedValue::NicPowerFlags".to_string(),
            });
        };
        if reg_subkey.is_empty() {
            return Ok(());
        }

        for (val_name, original) in entries {
            match original {
                Some(NicRegValue::String(s)) => {
                    env.reg_set_string(RegHive::Hklm, reg_subkey, val_name, s)?;
                }
                Some(NicRegValue::Dword(d)) => {
                    env.reg_set_dword(RegHive::Hklm, reg_subkey, val_name, *d)?;
                }
                None => env.reg_delete_value(RegHive::Hklm, reg_subkey, val_name)?,
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::win::mock::MockEnv;
    use crate::win::{NetworkAdapterInfo, NetworkAdapterKind};

    fn nic_with_flags(
        flags: Vec<&str>,
        driver_reg_path: &str,
        power_entries: Vec<(&str, NicRegValue)>,
    ) -> NetworkAdapterInfo {
        NetworkAdapterInfo {
            name: "Ethernet".to_string(),
            description: "Intel I225-V".to_string(),
            adapter_guid: "{test}".to_string(),
            kind: NetworkAdapterKind::Ethernet,
            is_primary: true,
            link_speed_mbps: 1000,
            ipv4_address: Some("192.168.1.5".to_string()),
            gateway_ipv4: Some("192.168.1.1".to_string()),
            dns_servers: vec!["1.1.1.1".to_string()],
            latency_flags: flags.into_iter().map(str::to_string).collect(),
            nagle_disabled: false,
            driver_reg_path: driver_reg_path.to_string(),
            power_flag_entries: power_entries
                .into_iter()
                .map(|(k, v)| (k.to_string(), v))
                .collect(),
        }
    }

    #[test]
    fn classifies_eee_as_warn_moderation_as_info_and_clean_as_ok() {
        let env = MockEnv::new();
        let nic_key =
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}\0001";
        env.set_network_adapters(vec![nic_with_flags(
            vec!["Energy-Efficient Ethernet (EEE)", "Interrupt Moderation"],
            nic_key,
            vec![("*EEE", NicRegValue::String("1".to_string()))],
        )]);
        let warn = NetworkNicPowerCheck.scan(&env).unwrap();
        assert_eq!(warn.severity, Severity::Warn);
        assert!(warn.can_fix);
        assert!(warn.is_optional_tweak);

        env.set_network_adapters(vec![nic_with_flags(
            vec!["Interrupt Moderation"],
            nic_key,
            Vec::new(),
        )]);
        let info = NetworkNicPowerCheck.scan(&env).unwrap();
        assert_eq!(info.severity, Severity::Info);
        assert!(!info.can_fix);

        env.set_network_adapters(vec![nic_with_flags(Vec::new(), nic_key, Vec::new())]);
        let ok = NetworkNicPowerCheck.scan(&env).unwrap();
        assert_eq!(ok.severity, Severity::Ok);
        assert!(!ok.can_fix);
    }

    #[test]
    fn fixes_nic_power_flags_preserving_types_and_restores_on_undo() {
        let env = MockEnv::new();
        let nic_key =
            r"SYSTEM\CurrentControlSet\Control\Class\{4d36e972-e325-11ce-bfc1-08002be10318}\0001";
        env.reg_set_string(RegHive::Hklm, nic_key, "*EEE", "1")
            .unwrap();
        env.reg_set_string(RegHive::Hklm, nic_key, "EnableGreenEthernet", "1")
            .unwrap();
        env.reg_set_dword(RegHive::Hklm, nic_key, "PowerSavingMode", 1)
            .unwrap();

        env.set_network_adapters(vec![nic_with_flags(
            vec![
                "Energy-Efficient Ethernet (EEE)",
                "Green Ethernet / GigaLite",
                "NIC Power Saving",
                "Interrupt Moderation",
            ],
            nic_key,
            vec![
                ("*EEE", NicRegValue::String("1".to_string())),
                ("EnableGreenEthernet", NicRegValue::String("1".to_string())),
                ("PowerSavingMode", NicRegValue::Dword(1)),
            ],
        )]);

        let before = NetworkNicPowerCheck.scan(&env).unwrap();
        assert_eq!(before.severity, Severity::Warn);
        assert!(before.can_fix);
        assert!(before.requires_elevation);
        assert!(before.requires_reboot);

        let saved = NetworkNicPowerCheck.capture_state(&env).unwrap();
        NetworkNicPowerCheck.apply_fix(&env).unwrap();

        // Interrupt Moderation remains informational while power-saving flags are cleared.
        let after = NetworkNicPowerCheck.scan(&env).unwrap();
        assert_eq!(after.severity, Severity::Info);
        assert!(!after.can_fix);
        assert_eq!(
            env.reg_get_string(RegHive::Hklm, nic_key, "*EEE")
                .unwrap()
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            env.reg_get_string(RegHive::Hklm, nic_key, "EnableGreenEthernet")
                .unwrap()
                .as_deref(),
            Some("0")
        );
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, nic_key, "PowerSavingMode")
                .unwrap(),
            Some(0)
        );

        NetworkNicPowerCheck.undo(&env, &saved).unwrap();
        let restored = NetworkNicPowerCheck.scan(&env).unwrap();
        assert_eq!(restored.severity, Severity::Warn);
        assert!(restored.can_fix);
        assert_eq!(
            env.reg_get_string(RegHive::Hklm, nic_key, "*EEE")
                .unwrap()
                .as_deref(),
            Some("1")
        );
        assert_eq!(
            env.reg_get_dword(RegHive::Hklm, nic_key, "PowerSavingMode")
                .unwrap(),
            Some(1)
        );
    }
}
