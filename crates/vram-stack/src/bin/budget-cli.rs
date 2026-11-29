use std::io::{self, BufRead};
use vram_policy::{Policy, Sample};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut policy = Policy::default();
    let stdin = io::stdin();
    let mut count = 0u64;

    println!(
        "sample,budget_mib,usage_mib,global_mib,pending_mib,\
        local_margin,global_margin,effective_margin,pressure,\
        required_128,optional_128"
    );

    for line in stdin.lock().lines() {
        let line = line?;

        let fields = line
            .split(",")
            .map(str::parse::<u64>)
            .collect::<Result<Vec<_>, _>>()?;

        let [budget_mib, usage_mib, global_mib, pending_mib] = fields.as_slice() else {
            return Err("INVALID_SAMPLE_FIELDS".into());
        };

        let sample = Sample {
            budget_mib: *budget_mib,
            usage_mib: *usage_mib,
            global_mib: *global_mib,
            pending_mib: *pending_mib,
        };

        let decision = policy
            .update(sample)
            .map_err(|e| format!("TELEMETRY_ERROR: {e:?}"))?;

        println!(
            "{count},{budget_mib},{usage_mib},{global_mib},\
            {pending_mib},{},{},{},{:?},{},{}",
            decision.headroom.local_mib,
            decision.headroom.global_mib,
            decision.headroom.effective_mib,
            decision.pressure,
            decision.allow_required(128),
            decision.allow_optional(128),
        );

        count += 1;
    }

    if count == 0 {
        return Err("NO_SAMPLES".into());
    }

    eprintln!("POLICY_SAMPLES={count}");
    eprintln!("POLICY_CLI_PASS");

    Ok(())
}
