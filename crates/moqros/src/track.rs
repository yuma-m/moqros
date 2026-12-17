//! MoQ plumbing shared by the image and data broadcasts: announcing a broadcast with its catalog,
//! writing groups within moqros's limits, and reading a track group after group.

use std::time::Duration;

use bytes::{Bytes, BytesMut};
use hang::catalog::Catalog;
use moq_net::frame::Frame;

use crate::catalog::{MoqrosCatalog, MoqrosSection};
use crate::error::Wrap;
use crate::{Error, Result};

/// Most frames moqros writes into one group, before starting the next.
pub(crate) const MAX_GROUP_FRAMES: usize = 8192;
/// Most bytes moqros writes into one group, before starting the next.
pub(crate) const MAX_GROUP_BYTES: u64 = 32 * 1024 * 1024;

/// One announced broadcast and its catalog track. Withdraws the broadcast when dropped.
pub(crate) struct BroadcastWriter {
	name: String,
	route: moq_net::origin::Route,
	catalog: moq_json::snapshot::Producer<MoqrosCatalog>,
	/// Start of the last catalog group, in ms: each one must start later.
	last_catalog: Option<u64>,
}

impl BroadcastWriter {
	/// Create the broadcast `name`, with an empty catalog track. Nobody sees it until
	/// [`Self::announce`], so create its tracks first.
	pub(crate) fn create(origin: &moq_net::origin::Producer, name: &str) -> Result<Self> {
		let route = origin.route(name, moq_net::origin::RouteOptions::hidden()).moq()?;
		let track = route
			.broadcast()
			.create_track(Catalog::DEFAULT_NAME, Catalog::default_track_info())
			.ok_or_else(|| Error::Moq(format!("track {} already exists", Catalog::DEFAULT_NAME).into()))?;
		// Without deltas, each catalog is a whole JSON document in a group of its own, which every
		// hang reader understands.
		let catalog =
			moq_json::snapshot::Producer::new(track, moq_json::snapshot::Config::default().with_deltas(false));
		Ok(Self {
			name: name.to_string(),
			route,
			catalog,
			last_catalog: None,
		})
	}

	/// Make the broadcast visible to subscribers.
	pub(crate) fn announce(&self) -> Result<()> {
		self.route.announce().moq()
	}

	/// Broadcast name, relative to the relay URL.
	pub(crate) fn name(&self) -> &str {
		&self.name
	}

	pub(crate) fn create_track(&self, name: &str, info: moq_net::track::Info) -> Result<moq_net::track::Producer> {
		self.route
			.broadcast()
			.create_track(name, info)
			.ok_or_else(|| Error::Moq(format!("track {name} already exists").into()))
	}

	/// Replace the catalog subscribers see from media timestamp `pts` (µs) on, the time of the
	/// first frame it describes. An unchanged catalog writes nothing.
	pub(crate) fn publish_catalog(&mut self, catalog: &MoqrosCatalog, pts: u64) -> Result<()> {
		let pts = pts / 1000;
		// moq-net refuses a group that doesn't start after the previous one.
		let start = match self.last_catalog {
			Some(last) => pts.max(last + 1),
			None => pts,
		};
		let timestamp = moq_net::Timestamp::from_millis(start).map_err(|_| Error::Timestamp)?;
		if self.catalog.update(catalog, timestamp).hang()?.is_some() {
			self.last_catalog = Some(start);
		}
		Ok(())
	}
}

#[cfg(test)]
impl BroadcastWriter {
	/// Start of the last catalog group, in ms.
	pub(crate) fn last_catalog(&self) -> Option<u64> {
		self.last_catalog
	}
}

impl Drop for BroadcastWriter {
	fn drop(&mut self) {
		self.route.broadcast().close();
	}
}

/// Writes frames into the groups of one track, keeping each group within moqros's limits.
/// Finishes the open group when dropped.
pub(crate) struct GroupWriter {
	track: moq_net::track::Producer,
	group: Option<moq_net::group::Producer>,
	/// Start a new group with the next frame, even if one is open.
	new_group: bool,
	/// What [`Self::group`] has used of the per-group limits.
	budget: GroupBudget,
}

impl GroupWriter {
	pub(crate) fn new(track: moq_net::track::Producer) -> Self {
		Self {
			track,
			group: None,
			new_group: false,
			budget: GroupBudget::default(),
		}
	}

	/// Whether, and with what priority, the track is subscribed to.
	pub(crate) fn demand(&self) -> moq_net::track::Demand {
		self.track.demand()
	}

	/// Finish the open group, if any, and start a new one with the next frame.
	pub(crate) fn start_group(&mut self) -> Result<()> {
		self.finish_group()?;
		self.new_group = true;
		Ok(())
	}

	/// Finish the open group, if any.
	pub(crate) fn finish_group(&mut self) -> Result<()> {
		self.new_group = false;
		if let Some(group) = self.group.take() {
			group.finish().moq()?;
		}
		Ok(())
	}

	/// Whether a group is open, or starts with the next frame.
	pub(crate) fn is_open(&self) -> bool {
		self.group.is_some() || self.new_group
	}

	/// Whether a frame with `payload` bytes still fits into the open group.
	pub(crate) fn fits(&self, payload: usize) -> bool {
		self.budget.fits(payload)
	}

	/// Whether the open group has used three quarters of either limit.
	pub(crate) fn nearly_full(&self) -> bool {
		self.budget.nearly_full()
	}

	/// Write one frame into the open group, starting one if there is none.
	pub(crate) fn write_frame(&mut self, timestamp: moq_net::Timestamp, payload: Bytes) -> Result<()> {
		let size = payload.len();
		match self.group.as_mut() {
			Some(group) => group.write_frame(Frame::new(timestamp, payload)).moq()?,
			None => self.append_group(Frame::new(timestamp, payload))?,
		}
		self.budget.add(size);
		Ok(())
	}

	/// Write one frame in the hang container into the open group, starting one if there is none.
	pub(crate) fn write_container(&mut self, frame: &hang::container::Frame) -> Result<()> {
		match self.group.as_mut() {
			Some(group) => frame.write_to(group).hang()?,
			None => {
				let mut buf = BytesMut::with_capacity(8 + frame.payload.len());
				frame.encode(&mut buf).hang()?;
				self.append_group(Frame::new(frame.timestamp, buf.freeze()))?;
			}
		}
		self.budget.add(frame.payload.len());
		Ok(())
	}

	fn append_group(&mut self, frame: Frame) -> Result<()> {
		self.new_group = false;
		self.group = Some(self.track.append_group(frame).moq()?);
		self.budget = GroupBudget::default();
		Ok(())
	}

	/// Frames written to the open group.
	#[cfg(test)]
	pub(crate) fn frames(&self) -> usize {
		self.budget.frames
	}
}

impl Drop for GroupWriter {
	fn drop(&mut self) {
		let _ = self.finish_group();
	}
}

/// How much of the per-group limits a group has used, so writers start a new group in time.
/// moq-net itself takes any size, but sheds a large group's oldest frames, and a reader joining
/// such a group misses its start.
#[derive(Debug, Default)]
struct GroupBudget {
	frames: usize,
	bytes: u64,
}

impl GroupBudget {
	/// Bytes a frame may add on top of its payload (hang's timestamp varint).
	const OVERHEAD: u64 = 8;

	fn fits(&self, payload: usize) -> bool {
		self.frames < MAX_GROUP_FRAMES && self.bytes + payload as u64 + Self::OVERHEAD <= MAX_GROUP_BYTES
	}

	fn add(&mut self, payload: usize) {
		self.frames += 1;
		self.bytes += payload as u64 + Self::OVERHEAD;
	}

	fn nearly_full(&self) -> bool {
		self.frames >= MAX_GROUP_FRAMES / 4 * 3 || self.bytes >= MAX_GROUP_BYTES / 4 * 3
	}
}

/// The catalog of a subscribed broadcast, following its updates.
pub(crate) struct CatalogWatch {
	/// `None` once the catalog track ended or failed: the last catalog stays.
	updates: Option<Box<hang::catalog::Consumer<serde_json::Map<String, serde_json::Value>>>>,
	catalog: Box<MoqrosCatalog>,
	section: MoqrosSection,
}

impl CatalogWatch {
	/// Follow `updates`, whose first catalog was `first`.
	pub(crate) fn new(
		updates: hang::catalog::Consumer<serde_json::Map<String, serde_json::Value>>,
		first: MoqrosCatalog,
	) -> Self {
		Self {
			updates: Some(Box::new(updates)),
			section: MoqrosSection::read(&first),
			catalog: Box::new(first),
		}
	}

	/// The current catalog.
	pub(crate) fn catalog(&self) -> &MoqrosCatalog {
		&self.catalog
	}

	/// The `moqros` section of the current catalog.
	pub(crate) fn section(&self) -> &MoqrosSection {
		&self.section
	}

	/// Whether the current catalog maps media timestamps to capture times.
	pub(crate) fn has_capture_times(&self) -> bool {
		self.section.capture_origin.is_some() || self.catalog.sync.clock.is_some()
	}

	/// The capture time of a frame with media timestamp `pts`, by the current catalog.
	pub(crate) fn capture_time(&self, pts: Duration) -> Option<Duration> {
		self.section.capture_time(&self.catalog, pts)
	}

	/// Resolves once the next catalog has replaced the current one. Never resolves after the
	/// catalog track ended; the media tracks end with it anyway.
	pub(crate) async fn changed(&mut self) {
		let Some(updates) = self.updates.as_mut() else {
			return std::future::pending().await;
		};
		match updates.next().await {
			Ok(Some(catalog)) => {
				self.section = MoqrosSection::read(&catalog.value);
				*self.catalog = catalog.value;
			}
			Ok(None) => self.updates = None,
			Err(err) => {
				tracing::debug!(%err, "catalog update failed, keeping the last catalog");
				self.updates = None;
			}
		}
	}
}

/// Watches who serves one subscribed broadcast.
///
/// A relay doesn't end a subscription when the broadcast's publisher goes away: the track just
/// goes quiet. Nor does it move the subscription when another publisher of the same name takes
/// over. So a subscription ends when its publisher goes offline or is replaced, and the caller
/// resubscribes to whatever serves the name next.
pub(crate) struct RouteWatch {
	following: moq_net::origin::Following,
	name: String,
}

impl RouteWatch {
	/// Follow `name` on `consumer`, until its first publisher's broadcast is available.
	async fn first(consumer: &moq_net::origin::Consumer, name: &str) -> Result<(Self, moq_net::broadcast::Consumer)> {
		let mut following = consumer.follow(name, None).moq()?;
		let broadcast = match following.available().await {
			Ok(Some(broadcast)) => broadcast,
			Ok(None) | Err(moq_net::Error::Closed) => return Err(Error::NotAnnounced(name.to_string())),
			Err(err) => return Err(Error::Moq(err.into())),
		};
		let watch = Self {
			following,
			name: name.to_string(),
		};
		Ok((watch, broadcast))
	}

	/// Resolves once the broadcast's publisher went offline or was replaced. Never resolves once
	/// the origin closes; the track ends then anyway.
	async fn changed(&mut self) -> &'static str {
		match self.following.available().await {
			Ok(Some(_)) => "replaced",
			Ok(None) => "offline",
			Err(moq_net::Error::Closed) => std::future::pending().await,
			Err(err) => {
				tracing::debug!(%err, broadcast = self.name, "following the broadcast failed");
				"failed"
			}
		}
	}
}

/// Reads the frames of one track, group after group, until the track ends or its broadcast's
/// route changes.
pub(crate) struct GroupReader {
	frames: Frames,
	route: RouteWatch,
	ended: bool,
}

impl GroupReader {
	/// Subscribe to `track`. With `skip`, the reader jumps to a newer group as soon as one
	/// arrives, dropping the rest of the current one.
	async fn subscribe(
		broadcast: &moq_net::broadcast::Consumer,
		track: &str,
		skip: bool,
		route: RouteWatch,
	) -> Result<Self> {
		// The default joins at the live edge and drops a group as soon as a newer one starts. A
		// reader that skips nothing keeps a superseded group until it has read the rest of it, for
		// as long as the publisher keeps it.
		let subscription = match skip {
			true => moq_net::track::Subscription::default(),
			false => moq_net::track::Subscription::default().with_ranges([moq_net::track::Range::from(
				moq_net::track::Start::Live {
					min: Some(Duration::ZERO),
					max: None,
				},
			)]),
		};
		let track = broadcast
			.track(track)
			.moq()?
			.subscribe(subscription)
			.await
			.moq()?
			.ordered();
		Ok(Self {
			frames: Frames {
				track,
				group: None,
				skip,
			},
			route,
			ended: false,
		})
	}

	/// Next frame, or `None` once the track ends or the broadcast's route changes.
	async fn next_frame(&mut self) -> Result<Option<moq_net::frame::Frame>> {
		if self.ended {
			return Ok(None);
		}
		tokio::select! {
			// Frames first: whatever arrived before the route changed (e.g. a last stop command
			// sent just before the retraction) is still delivered.
			biased;
			frame = self.frames.next() => {
				let frame = frame?;
				self.ended = frame.is_none();
				Ok(frame)
			}
			change = self.route.changed() => {
				tracing::info!(broadcast = self.route.name, change, "broadcast publisher changed, ending the subscription");
				self.ended = true;
				Ok(None)
			}
		}
	}
}

/// A subscribed broadcast whose first catalog has arrived, before one of its tracks is read.
pub(crate) struct OpenBroadcast {
	broadcast: moq_net::broadcast::Consumer,
	catalog: CatalogWatch,
	route: RouteWatch,
}

impl OpenBroadcast {
	/// Wait for `name` to be announced on `origin` and read its first catalog. Also follows the
	/// broadcast's publisher, which the subscription ends with.
	pub(crate) async fn open(origin: &moq_net::origin::Producer, name: &str) -> Result<Self> {
		let (route, broadcast) = RouteWatch::first(&origin.consume(), name).await?;
		let mut updates = MoqrosCatalog::subscribe(&broadcast).await.hang()?;
		let first = updates
			.next()
			.await
			.hang()?
			.ok_or_else(|| Error::NoTracks(name.to_string()))?
			.value;
		Ok(Self {
			broadcast,
			catalog: CatalogWatch::new(updates, first),
			route,
		})
	}

	/// The first catalog.
	pub(crate) fn catalog(&self) -> &MoqrosCatalog {
		self.catalog.catalog()
	}

	/// Subscribe to `track`; `skip` as for [`GroupReader::subscribe`].
	pub(crate) async fn subscribe(self, track: &str, skip: bool) -> Result<TrackReader> {
		Ok(TrackReader {
			frames: GroupReader::subscribe(&self.broadcast, track, skip, self.route).await?,
			catalog: self.catalog,
			_broadcast: self.broadcast,
		})
	}
}

/// Reads one track of a broadcast while following the broadcast's catalog.
pub(crate) struct TrackReader {
	_broadcast: moq_net::broadcast::Consumer,
	frames: GroupReader,
	catalog: CatalogWatch,
}

impl TrackReader {
	/// The current catalog of the broadcast.
	pub(crate) fn catalog(&self) -> &CatalogWatch {
		&self.catalog
	}

	/// Next frame, or `None` once the track ends or the broadcast's route changes.
	///
	/// A catalog update that arrived first is applied first, so a new capture origin comes
	/// before the frames stamped against it.
	pub(crate) async fn next_frame(&mut self) -> Result<Option<moq_net::frame::Frame>> {
		loop {
			tokio::select! {
				biased;
				() = self.catalog.changed() => {}
				frame = self.frames.next_frame() => return frame,
			}
		}
	}
}

/// The frames of one track, group after group.
struct Frames {
	track: moq_net::track::Ordered,
	group: Option<moq_net::group::Consumer>,
	/// Jump to a newer group as soon as one arrives, dropping the rest of the current one.
	skip: bool,
}

impl Frames {
	/// Next frame, or `None` once the track ends.
	async fn next(&mut self) -> Result<Option<moq_net::frame::Frame>> {
		loop {
			let Some(group) = self.group.as_mut() else {
				match self.track.next_group().await.moq()? {
					Some(group) => self.group = Some(group),
					None => return Ok(None),
				}
				continue;
			};

			let frame = if self.skip {
				tokio::select! {
					biased;
					// A newer group starts with a keyframe (or a complete message), so the rest of
					// this one can go.
					next = self.track.next_group() => {
						match next.moq()? {
							Some(group) => self.group = Some(group),
							None => return Ok(None),
						}
						continue;
					}
					frame = group.read_frame() => frame,
				}
			} else {
				group.read_frame().await
			};
			match frame {
				Ok(Some(frame)) => return Ok(Some(frame)),
				Ok(None) => self.group = None,
				Err(err) => {
					tracing::debug!(%err, "group ended early, waiting for the next one");
					self.group = None;
				}
			}
		}
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	/// Republishing the same catalog writes no group; a changed one does.
	#[tokio::test]
	async fn unchanged_catalog_writes_nothing() {
		let origin = moq_tokio::origin::spawn();
		let mut writer = BroadcastWriter::create(&origin, "camera").unwrap();
		let mut catalog = MoqrosCatalog::default();
		writer.publish_catalog(&catalog, 0).unwrap();
		assert_eq!(writer.last_catalog, Some(0));

		writer.publish_catalog(&catalog, 5_000).unwrap();
		assert_eq!(writer.last_catalog, Some(0));

		catalog.ext.insert("moqros".into(), serde_json::json!({ "version": 1 }));
		writer.publish_catalog(&catalog, 5_000).unwrap();
		assert_eq!(writer.last_catalog, Some(5));
	}
}
