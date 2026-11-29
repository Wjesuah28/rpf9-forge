pub const PHYSICAL_MIB: u64 = 6144;
pub const GLOBAL_TARGET_MIB: u64 = 4800;
pub const LOCAL_RESERVE_MIB: u64 = 512;

const ELEVATED_ENTER: u64 = 800;
const CRITICAL_ENTER: u64 = 256;
const CRITICAL_EXIT: u64 = 384;
const NORMAL_EXIT: u64 = 1024;
const RECOVERY_SAMPLES: u8 = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Pressure {
    Normal,
    Elevated,
    Critical,
}

#[derive(Debug, Clone, Copy)]
pub struct Sample {
    pub budget_mib: u64,
    pub usage_mib: u64,
    pub global_mib: u64,
    pub pending_mib: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Headroom {
    pub local_mib: u64,
    pub global_mib: u64,
    pub effective_mib: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TelemetryError {
    InvalidBudget,
    InvalidUsage,
    InvalidGlobalUsage,
}

impl Sample {
    pub fn headroom(self) -> Result<Headroom, TelemetryError> {
        if self.budget_mib == 0 || self.budget_mib > PHYSICAL_MIB {
            return Err(TelemetryError::InvalidBudget);
        }

        if self.usage_mib > PHYSICAL_MIB {
            return Err(TelemetryError::InvalidUsage);
        }

        if self.global_mib > PHYSICAL_MIB {
            return Err(TelemetryError::InvalidGlobalUsage);
        }

        let local_mib = self
            .budget_mib
            .saturating_sub(self.usage_mib)
            .saturating_sub(LOCAL_RESERVE_MIB);

        let global_mib = GLOBAL_TARGET_MIB.saturating_sub(self.global_mib);

        let effective_mib = local_mib.min(global_mib).saturating_sub(self.pending_mib);

        Ok(Headroom {
            local_mib,
            global_mib,
            effective_mib,
        })
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decision {
    pub pressure: Pressure,
    pub headroom: Headroom,
}

impl Decision {
    pub fn allow_required(self, request_mib: u64) -> bool {
        request_mib > 0 && request_mib <= self.headroom.effective_mib
    }

    pub fn allow_optional(self, request_mib: u64) -> bool {
        self.pressure == Pressure::Normal
            && request_mib > 0
            && self
                .headroom
                .effective_mib
                .checked_sub(request_mib)
                .is_some_and(|remaining| remaining > ELEVATED_ENTER)
    }
}

#[derive(Debug)]
pub struct Policy {
    pressure: Pressure,
    recovery_streak: u8,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            pressure: Pressure::Critical,
            recovery_streak: 0,
        }
    }
}

impl Policy {
    pub fn update(&mut self, sample: Sample) -> Result<Decision, TelemetryError> {
        let headroom = match sample.headroom() {
            Ok(value) => value,
            Err(error) => {
                self.pressure = Pressure::Critical;
                self.recovery_streak = 0;
                return Err(error);
            }
        };

        let margin = headroom.effective_mib;

        if margin <= CRITICAL_ENTER {
            self.pressure = Pressure::Critical;
            self.recovery_streak = 0;
        } else {
            match self.pressure {
                Pressure::Normal => {
                    if margin <= ELEVATED_ENTER {
                        self.pressure = Pressure::Elevated;
                    }

                    self.recovery_streak = 0;
                }

                Pressure::Elevated => {
                    self.try_recover(margin >= NORMAL_EXIT, Pressure::Normal);
                }

                Pressure::Critical => {
                    self.try_recover(margin >= CRITICAL_EXIT, Pressure::Elevated);
                }
            }
        }

        Ok(Decision {
            pressure: self.pressure,
            headroom,
        })
    }

    fn try_recover(&mut self, condition: bool, target: Pressure) {
        if !condition {
            self.recovery_streak = 0;
            return;
        }

        self.recovery_streak = self.recovery_streak.saturating_add(1);

        if self.recovery_streak >= RECOVERY_SAMPLES {
            self.pressure = target;
            self.recovery_streak = 0;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(global_mib: u64) -> Sample {
        Sample {
            budget_mib: 5652,
            usage_mib: 2048,
            global_mib,
            pending_mib: 0,
        }
    }

    fn normal_policy() -> Policy {
        let mut policy = Policy::default();

        for _ in 0..6 {
            policy.update(sample(3000)).unwrap();
        }

        assert_eq!(policy.pressure, Pressure::Normal);
        policy
    }

    #[test]
    fn reference_four_gib_scenario() {
        let input = Sample {
            budget_mib: 5652,
            usage_mib: 4096,
            global_mib: 4265,
            pending_mib: 0,
        };

        let result = input.headroom().unwrap();

        assert_eq!(result.local_mib, 1044);
        assert_eq!(result.global_mib, 535);
        assert_eq!(result.effective_mib, 535);
    }

    #[test]
    fn local_budget_can_be_limiting() {
        let input = Sample {
            budget_mib: 4300,
            usage_mib: 3600,
            global_mib: 3700,
            pending_mib: 0,
        };

        assert_eq!(input.headroom().unwrap().effective_mib, 188);
    }

    #[test]
    fn pending_reservations_reduce_headroom() {
        let mut input = sample(4000);
        input.pending_mib = 128;

        assert_eq!(input.headroom().unwrap().effective_mib, 672);
    }

    #[test]
    fn pending_overflow_saturates_to_zero() {
        let mut input = sample(4000);
        input.pending_mib = u64::MAX;

        assert_eq!(input.headroom().unwrap().effective_mib, 0);
    }

    #[test]
    fn over_budget_does_not_underflow() {
        let mut input = sample(4000);
        input.usage_mib = 6000;

        assert_eq!(input.headroom().unwrap().effective_mib, 0);
    }

    #[test]
    fn global_target_exceeded() {
        assert_eq!(sample(5000).headroom().unwrap().effective_mib, 0);
    }

    #[test]
    fn immediate_elevated_pressure() {
        let mut policy = normal_policy();
        let result = policy.update(sample(4000)).unwrap();

        assert_eq!(result.pressure, Pressure::Elevated);
    }

    #[test]
    fn immediate_critical_pressure() {
        let mut policy = normal_policy();
        let result = policy.update(sample(4544)).unwrap();

        assert_eq!(result.pressure, Pressure::Critical);
    }

    #[test]
    fn recovery_requires_consecutive_samples() {
        let mut policy = Policy::default();

        for _ in 0..2 {
            assert_eq!(
                policy.update(sample(4300)).unwrap().pressure,
                Pressure::Critical
            );
        }

        policy.update(sample(4500)).unwrap();

        for _ in 0..2 {
            assert_eq!(
                policy.update(sample(4300)).unwrap().pressure,
                Pressure::Critical
            );
        }

        assert_eq!(
            policy.update(sample(4300)).unwrap().pressure,
            Pressure::Elevated
        );
    }

    #[test]
    fn elevated_recovery_uses_hysteresis() {
        let mut policy = normal_policy();
        policy.update(sample(4000)).unwrap();

        for _ in 0..10 {
            assert_eq!(
                policy.update(sample(3900)).unwrap().pressure,
                Pressure::Elevated
            );
        }

        for _ in 0..3 {
            policy.update(sample(3700)).unwrap();
        }

        assert_eq!(policy.pressure, Pressure::Normal);
    }

    #[test]
    fn optional_admission_preserves_margin() {
        let mut policy = normal_policy();
        let decision = policy.update(sample(3000)).unwrap();

        assert!(decision.allow_optional(999));
        assert!(!decision.allow_optional(1000));
        assert!(!decision.allow_optional(u64::MAX));
        assert!(!decision.allow_optional(0));
    }

    #[test]
    fn elevated_pressure_blocks_optional_requests() {
        let mut policy = normal_policy();
        let decision = policy.update(sample(4000)).unwrap();

        assert!(!decision.allow_optional(1));
        assert!(decision.allow_required(128));
        assert!(!decision.allow_required(801));
    }

    #[test]
    fn critical_pressure_can_admit_small_required_request() {
        let mut policy = normal_policy();
        let decision = policy.update(sample(4600)).unwrap();

        assert_eq!(decision.pressure, Pressure::Critical);
        assert!(!decision.allow_optional(1));
        assert!(decision.allow_required(128));
        assert!(!decision.allow_required(201));
    }

    #[test]
    fn invalid_telemetry_fails_closed() {
        let mut policy = normal_policy();

        let mut input = sample(3000);
        input.budget_mib = 0;

        assert_eq!(policy.update(input), Err(TelemetryError::InvalidBudget));

        assert_eq!(policy.pressure, Pressure::Critical);
    }

    #[test]
    fn impossible_measurements_are_rejected() {
        let mut input = sample(3000);
        input.global_mib = 6145;

        assert_eq!(input.headroom(), Err(TelemetryError::InvalidGlobalUsage));

        input.global_mib = 3000;
        input.usage_mib = 6145;

        assert_eq!(input.headroom(), Err(TelemetryError::InvalidUsage));
    }
}
