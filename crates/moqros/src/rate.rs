//! Maps a bandwidth estimate onto the bitrate a video encoder should produce at.
//!
//! A port of the core of `moq_mux::rate`, without its dependency tree: give bandwidth back at
//! once when the uplink closes, take it back slowly when it opens, and ignore jitter.

use std::time::{Duration, Instant};

/// Moves smaller than 1/`HYSTERESIS` (5%) of the current target are ignored, so a jittering
/// estimate doesn't reconfigure the encoder on every sample.
const HYSTERESIS: u64 = 20;

/// How long the target takes to climb by its own size: 25% of it per second.
///
/// Drops ignore this and apply at once: overshooting a closing uplink stalls the video, while
/// undershooting an opening one costs a few seconds of lower quality.
const RAMP: Duration = Duration::from_secs(4);

/// How long a resumed rendition keeps going before it may pause again, so an estimate hovering
/// around the band boundary doesn't flap it on and off.
const RESUME_HOLD: Duration = RAMP;

/// How an estimate maps onto a target bitrate, in bit/s.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Policy {
	/// Upper bound, the bitrate configured for the rendition. An estimate only takes the target
	/// down from here.
	pub(crate) max: u64,
	/// Lower bound, a tenth of `max`. Below it the video isn't worth sending, so the target holds
	/// here and the transport sheds the excess.
	pub(crate) min: u64,
	/// The ceiling of the next lower rendition of the same images, if any.
	///
	/// A grant below the band boundary `(max + 2 * lower) / 3` disables this rendition, since the
	/// lower one then serves viewers better than a starved copy of this one. It only disables
	/// while the session probes for it, since nothing else could raise the estimate to resume it.
	pub(crate) lower: Option<u64>,
}

impl Policy {
	pub(crate) fn new(max: u64) -> Self {
		Self {
			max,
			min: max / 10,
			lower: None,
		}
	}

	pub(crate) fn with_lower(mut self, lower: Option<u64>) -> Self {
		self.lower = lower;
		self
	}

	fn boundary(&self) -> Option<u64> {
		let lower = self.lower.filter(|lower| *lower < self.max)?;
		let boundary = (u128::from(self.max) + 2 * u128::from(lower)) / 3;
		// Below `max`, which fits a `u64`.
		Some(u64::try_from(boundary).unwrap_or(self.max))
	}
}

/// What an encoder should be doing.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Target {
	/// Encode at this many bit/s.
	Enabled(u64),
	/// Stop encoding. Only a [`Policy`] with a [`lower`](Policy::lower) rendition asks for this.
	Disabled,
}

/// Turns each estimate into a target bitrate, per a [`Policy`].
#[derive(Clone, Debug)]
pub(crate) struct Control {
	policy: Policy,
	target: u64,
	enabled: bool,
	/// Whether the session probes for this rendition, which disabling needs.
	probed: bool,
	/// When the target last moved, anchoring the [`RAMP`] limit.
	applied: Option<Instant>,
	/// When the rendition last resumed, anchoring [`RESUME_HOLD`].
	resumed: Option<Instant>,
}

impl Control {
	/// Start at [`Policy::max`]: until an estimate says otherwise, send what was configured.
	pub(crate) fn new(policy: Policy) -> Self {
		Self {
			target: policy.max,
			policy,
			enabled: true,
			probed: false,
			applied: None,
			resumed: None,
		}
	}

	#[cfg(test)]
	pub(crate) fn policy(&self) -> Policy {
		self.policy
	}

	#[cfg(test)]
	fn target(&self) -> Target {
		match self.enabled {
			true => Target::Enabled(self.target),
			false => Target::Disabled,
		}
	}

	pub(crate) fn set_probed(&mut self, probed: bool) {
		self.probed = probed;
	}

	/// Follow `policy` from the next [`update`](Self::update). A new `max` or `min` starts over
	/// from the new ceiling.
	pub(crate) fn set_policy(&mut self, policy: Policy) {
		if policy.max == self.policy.max && policy.min == self.policy.min {
			self.policy = policy;
		} else {
			let (enabled, probed) = (self.enabled, self.probed);
			*self = Self::new(policy);
			self.enabled = enabled;
			self.probed = probed;
		}
	}

	fn resume(&mut self, now: Instant) {
		self.enabled = true;
		self.applied = Some(now);
		self.resumed = Some(now);
	}

	/// Feed the estimate observed at `now`, returning the new target when it moved enough to be
	/// worth applying.
	///
	/// A `None` estimate holds the current target: losing the estimate is not evidence that the
	/// uplink got better. A paused rendition resumes, though, since without an estimate nothing
	/// could ever resume it.
	pub(crate) fn update(&mut self, estimate: Option<u64>, now: Instant) -> Option<Target> {
		let Some(estimate) = estimate else {
			if self.enabled {
				return None;
			}
			self.resume(now);
			return Some(Target::Enabled(self.target));
		};
		let min = self.policy.min.min(self.policy.max);
		let desired = estimate.clamp(min, self.policy.max);
		let boundary = self.policy.boundary().filter(|_| self.probed);

		if !self.enabled {
			let resume = match boundary {
				Some(boundary) => {
					// Capped at the ceiling, or a boundary within the deadband of it could never be
					// cleared by an estimate clamped to that ceiling.
					let clear = boundary.saturating_add(band(boundary)).min(self.policy.max);
					if desired < clear {
						return None;
					}
					// Restart at the boundary and ramp: the estimate was measured while this
					// rendition sent nothing.
					boundary.clamp(min, self.policy.max)
				}
				// Nothing probes for it any more, so follow the grant like any rendition.
				None => desired,
			};
			self.target = resume;
			self.resume(now);
			return Some(Target::Enabled(resume));
		}

		let next = if desired <= self.target {
			desired
		} else {
			match self.applied {
				Some(applied) => grown(self.target, now.saturating_duration_since(applied))
					.min(desired)
					.clamp(min, self.policy.max),
				None => desired,
			}
		};

		// A suppressed move leaves `applied` alone, so the ramp allowance keeps growing until a
		// raise clears the deadband. A raise landing on the configured ceiling is exempt, or a
		// target that came within the deadband of it could never get back.
		let holding = self
			.resumed
			.is_some_and(|resumed| now.saturating_duration_since(resumed) < RESUME_HOLD);
		let disable = !holding && boundary.is_some_and(|boundary| desired < boundary);
		let under = boundary.is_some_and(|boundary| self.target < boundary);
		let settling = next > self.target && next == self.policy.max;
		let suppressed = next == self.target || (!settling && next.abs_diff(self.target) < band(self.target));
		if suppressed && !(disable && under) {
			return None;
		}
		if disable {
			self.enabled = false;
			return Some(Target::Disabled);
		}
		self.target = next;
		self.applied = Some(now);
		Some(Target::Enabled(next))
	}
}

/// Moves smaller than this are suppressed.
fn band(target: u64) -> u64 {
	target / HYSTERESIS
}

/// `target` plus the [`RAMP`] allowance for `elapsed`, saturating.
fn grown(target: u64, elapsed: Duration) -> u64 {
	let allowance = u128::from(target) * elapsed.as_nanos() / RAMP.as_nanos();
	target.saturating_add(u64::try_from(allowance).unwrap_or(u64::MAX))
}

#[cfg(test)]
mod tests {
	use super::*;

	fn control() -> Control {
		Control::new(Policy::new(4_000_000))
	}

	fn after(start: Instant, millis: u64) -> Instant {
		start + Duration::from_millis(millis)
	}

	#[test]
	fn drop_applies_immediately() {
		let mut control = control();
		assert_eq!(
			control.update(Some(2_000_000), Instant::now()),
			Some(Target::Enabled(2_000_000))
		);
		assert_eq!(control.target(), Target::Enabled(2_000_000));
	}

	#[test]
	fn missing_estimate_holds_the_target() {
		let mut control = control();
		let start = Instant::now();
		control.update(Some(2_000_000), start).unwrap();
		assert_eq!(control.update(None, after(start, 10_000)), None);
		assert_eq!(control.target(), Target::Enabled(2_000_000));
	}

	#[test]
	fn stays_within_min_and_max() {
		let mut control = control();
		assert_eq!(control.update(Some(100_000_000), Instant::now()), None);
		assert_eq!(control.update(Some(1), Instant::now()), Some(Target::Enabled(400_000)));
	}

	#[test]
	fn raise_is_ramp_limited() {
		let mut control = control();
		let start = Instant::now();
		control.update(Some(1_000_000), start).unwrap();
		assert_eq!(
			control.update(Some(4_000_000), after(start, 1000)),
			Some(Target::Enabled(1_250_000))
		);
	}

	/// The ramp allowance per 100 ms tick (2.5%) is under the deadband (5%), so suppressed raises
	/// must not reset the ramp anchor.
	#[test]
	fn suppressed_raises_do_not_starve_the_ramp() {
		let mut control = control();
		let start = Instant::now();
		control.update(Some(1_000_000), start).unwrap();
		let raised = (1..=10).find_map(|tick| {
			control
				.update(Some(4_000_000), after(start, 100 * tick))
				.map(|target| (tick, target))
		});
		assert_eq!(raised, Some((2, Target::Enabled(1_050_000))));
	}

	#[test]
	fn a_raise_reaching_the_ceiling_beats_hysteresis() {
		let mut control = control();
		let start = Instant::now();
		control.update(Some(1_000_000), start).unwrap();
		let last = (1..=200)
			.filter_map(|tick| control.update(Some(4_000_000), after(start, 100 * tick)))
			.last();
		assert_eq!(last, Some(Target::Enabled(4_000_000)));
		assert_eq!(control.update(Some(4_000_000), after(start, 60_000)), None);
	}

	#[test]
	fn jitter_stays_inside_the_deadband() {
		let mut control = control();
		let start = Instant::now();
		control.update(Some(2_000_000), start).unwrap();
		for tick in 1..=9 {
			assert_eq!(
				control.update(Some(2_000_000 + tick * 10_000), after(start, 100 * tick)),
				None
			);
		}
		assert_eq!(control.update(Some(1_950_000), after(start, 1000)), None);
	}

	/// A 5 Mbps rendition above a 2.5 Mbps one disables below 3.33 Mbps while probed, and resumes
	/// at the boundary once the grant clears it.
	#[test]
	fn higher_rendition_disables_and_resumes() {
		let mut control = Control::new(Policy::new(5_000_000).with_lower(Some(2_500_000)));
		let start = Instant::now();
		assert_eq!(control.update(Some(3_000_000), start), Some(Target::Enabled(3_000_000)));

		control.set_probed(true);
		assert_eq!(
			control.update(Some(3_000_000), after(start, 100)),
			Some(Target::Disabled)
		);
		assert_eq!(control.update(Some(3_400_000), after(start, 200)), None);
		assert_eq!(
			control.update(Some(5_000_000), after(start, 300)),
			Some(Target::Enabled(3_333_333))
		);
	}

	/// A resumed rendition keeps going for a while, even on a grant just under the boundary.
	#[test]
	fn resumed_rendition_does_not_flap() {
		let mut control = Control::new(Policy::new(5_000_000).with_lower(Some(2_500_000)));
		control.set_probed(true);
		let start = Instant::now();
		assert_eq!(control.update(Some(3_000_000), start), Some(Target::Disabled));
		assert_eq!(
			control.update(Some(3_600_000), after(start, 100)),
			Some(Target::Enabled(3_333_333))
		);
		assert_eq!(
			control.update(Some(3_000_000), after(start, 200)),
			Some(Target::Enabled(3_000_000))
		);
		assert_eq!(
			control.update(Some(3_000_000), after(start, 4_200)),
			Some(Target::Disabled)
		);
	}

	/// Without an estimate, nothing could resume a paused rendition, so it resumes at once.
	#[test]
	fn paused_rendition_resumes_without_an_estimate() {
		let mut control = Control::new(Policy::new(5_000_000).with_lower(Some(2_500_000)));
		control.set_probed(true);
		let start = Instant::now();
		control.update(Some(4_000_000), start).unwrap();
		assert_eq!(
			control.update(Some(3_000_000), after(start, 100)),
			Some(Target::Disabled)
		);
		assert_eq!(
			control.update(None, after(start, 200)),
			Some(Target::Enabled(4_000_000))
		);
		assert_eq!(control.update(None, after(start, 300)), None);
	}

	#[test]
	fn unprobed_rendition_never_disables() {
		let mut control = Control::new(Policy::new(5_000_000).with_lower(Some(2_500_000)));
		assert_eq!(
			control.update(Some(1_000_000), Instant::now()),
			Some(Target::Enabled(1_000_000))
		);
	}

	#[test]
	fn new_ceiling_starts_over() {
		let mut control = control();
		control.update(Some(1_000_000), Instant::now()).unwrap();
		control.set_policy(Policy::new(2_000_000));
		assert_eq!(control.target(), Target::Enabled(2_000_000));
		assert_eq!(
			control.update(Some(1_000_000), Instant::now()),
			Some(Target::Enabled(1_000_000))
		);
	}
}
