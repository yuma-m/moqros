//! Arbitrary (non-image) messages carried as hang JSON or binary data tracks.
//!
//! A data broadcast has a single track, [`DATA_TRACK`], described by the catalog's `json` section
//! ([`DataFormat::Json`]) or its `binary` section ([`DataFormat::Cdr`]). Each MoQ frame is one
//! message payload, as is; the catalog entry also names the ROS message type (`rosType`) so a
//! subscriber can republish it without being told.
//!
//! Messages published with [`DataPublisher::publish_at`] carry their capture time: the frame
//! timestamps are relative to the capture time in the catalog's `moqros.captureOrigin`, as for
//! video, and [`DataMessage::capture_time`] puts them back together.

use std::time::{Duration, Instant};

use bytes::Bytes;
use hang::catalog::PRIORITY;

use crate::catalog::{self, DATA_TRACK, MoqrosSection};
use crate::clock::StreamClock;
use crate::track::{BroadcastWriter, GroupWriter, TrackReader};
use crate::{Error, Result};

/// How long readers may still get a data group after a newer one started.
const MAX_AGE: Duration = Duration::from_secs(5);

/// How each message is serialized on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DataFormat {
	/// One UTF-8 JSON value per message, readable by any hang consumer (e.g. a browser).
	Json,
	/// The message's ROS serialization (CDR), as received from the middleware.
	Cdr,
}

crate::names::named_enum!(DataFormat, "data format", {
	Json => "json",
	Cdr => "cdr",
});

/// How messages map onto MoQ groups.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum DataMode {
	/// Latest value: every message is a group of its own, and a subscriber that falls behind
	/// skips to the newest one. Suits sensor data and state.
	#[default]
	Snapshot,
	/// Lossless log: messages go into one group and are delivered in order. A group that
	/// reaches moqros's group limits (8192 messages or 32 MB) is closed and the next one continues.
	Stream,
}

crate::names::named_enum!(DataMode, "data mode", {
	Snapshot => "snapshot",
	Stream => "stream",
});

/// Describes a data track: given to [`Publisher::create_data_broadcast`](crate::Publisher::create_data_broadcast),
/// and read back from the catalog by [`DataSubscriber::settings`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct DataSettings {
	/// Serialization of each message.
	pub format: DataFormat,
	/// How messages map onto MoQ groups.
	pub mode: DataMode,
	/// ROS message type, e.g. `sensor_msgs/msg/Imu`.
	pub ros_type: Option<String>,
}

impl DataSettings {
	/// `format` in the default [`DataMode`], without a ROS type.
	pub fn new(format: DataFormat) -> Self {
		Self {
			format,
			mode: DataMode::default(),
			ros_type: None,
		}
	}

	/// Set [`DataSettings::mode`].
	pub fn with_mode(mut self, mode: DataMode) -> Self {
		self.mode = mode;
		self
	}

	/// Set [`DataSettings::ros_type`].
	pub fn with_ros_type(mut self, ros_type: impl Into<String>) -> Self {
		self.ros_type = Some(ros_type.into());
		self
	}
}

/// Writes messages into one MoQ data broadcast.
pub struct DataPublisher {
	settings: DataSettings,
	/// The timeline of both [`DataPublisher::publish`] and [`DataPublisher::publish_at`].
	clock: StreamClock,
	/// The monotonic clock [`DataPublisher::publish`] reads send times from; [`Self::clock`]
	/// counts them from the first message.
	created: Instant,
	/// Which of [`DataPublisher::publish`] and [`DataPublisher::publish_at`] stamps this
	/// broadcast, once the first message chose.
	stamps: Option<Stamps>,
	/// What the catalog announces in its `moqros` section.
	section: MoqrosSection,
	// Declared before `broadcast`, so the open group is finished before the broadcast closes.
	track: GroupWriter,
	broadcast: BroadcastWriter,
}

impl DataPublisher {
	pub(crate) fn new(origin: &moq_net::origin::Producer, name: &str, settings: DataSettings) -> Result<Self> {
		let section = MoqrosSection::default();
		let catalog = catalog::data(&settings, &section)?;
		let mut broadcast = BroadcastWriter::create(origin, name)?;
		let track = broadcast.create_track(DATA_TRACK, track_info(settings.format))?;
		broadcast.publish_catalog(&catalog, 0)?;
		broadcast.announce()?;
		tracing::info!(
			broadcast = name,
			format = %settings.format,
			mode = %settings.mode,
			ros_type = settings.ros_type.as_deref().unwrap_or_default(),
			"announced data broadcast"
		);

		Ok(Self {
			settings,
			clock: StreamClock::default(),
			created: Instant::now(),
			stamps: None,
			section,
			track: GroupWriter::new(track),
			broadcast,
		})
	}

	/// Broadcast name, relative to the relay URL.
	pub fn name(&self) -> &str {
		self.broadcast.name()
	}

	/// The settings this track was created with.
	pub fn settings(&self) -> &DataSettings {
		&self.settings
	}

	/// Send one message payload, serialized as [`DataSettings::format`] says, stamped with the
	/// time it was sent.
	///
	/// Fails with [`Error::InvalidSettings`] on a broadcast that [`DataPublisher::publish_at`]
	/// already stamped with capture times.
	pub fn publish(&mut self, payload: impl Into<Bytes>) -> Result<()> {
		self.stamp_with(Stamps::SendTime)?;
		let pts = self.clock.micros(self.created.elapsed());
		let timestamp = moq_net::Timestamp::from_micros(pts).map_err(|_| Error::Timestamp)?;
		self.write(timestamp, payload.into())
	}

	/// Send one message payload captured at `capture` (e.g. its ROS `header.stamp`, as a time
	/// since the epoch of whatever clock stamped it), so subscribers get it back as
	/// [`DataMessage::capture_time`].
	///
	/// Capture times map onto the broadcast's timeline as video timestamps do: they must
	/// increase, a repeated or slightly earlier one is nudged forward, and a capture clock that
	/// jumps back by over a second (e.g. a looping rosbag) re-anchors the timeline, which
	/// republishes the catalog.
	///
	/// The two timelines don't mix: this fails with [`Error::InvalidSettings`] on a broadcast
	/// that [`DataPublisher::publish`] already stamped with send times.
	pub fn publish_at(&mut self, capture: Duration, payload: impl Into<Bytes>) -> Result<()> {
		self.stamp_with(Stamps::CaptureTime)?;
		let pts = self.clock.micros(capture);
		let origin = self.clock.origin_micros();
		if origin != self.section.capture_origin {
			self.section.capture_origin = origin;
			self.broadcast
				.publish_catalog(&catalog::data(&self.settings, &self.section)?, pts)?;
		}
		let timestamp = moq_net::Timestamp::from_micros(pts).map_err(|_| Error::Timestamp)?;
		self.write(timestamp, payload.into())
	}

	/// Stamp this broadcast's messages as `stamps` says, unless earlier ones were stamped the
	/// other way: a subscriber would then read send times as capture times.
	fn stamp_with(&mut self, stamps: Stamps) -> Result<()> {
		if *self.stamps.get_or_insert(stamps) == stamps {
			return Ok(());
		}
		Err(Error::InvalidSettings(format!(
			"data broadcast {:?} mixes publish (send times) and publish_at (capture times)",
			self.name()
		)))
	}

	fn write(&mut self, timestamp: moq_net::Timestamp, payload: Bytes) -> Result<()> {
		match self.settings.mode {
			DataMode::Snapshot => {
				self.track.write_frame(timestamp, payload)?;
				self.track.finish_group()?;
			}
			DataMode::Stream => {
				if !self.track.fits(payload.len()) {
					self.track.finish_group()?;
				}
				self.track.write_frame(timestamp, payload)?;
			}
		}
		Ok(())
	}
}

/// The data track's properties. JSON is small and repetitive, so the transport DEFLATEs it; CDR
/// stays as is, since large binary messages (e.g. point clouds) would cost CPU for little gain.
fn track_info(format: DataFormat) -> moq_net::track::Info {
	let info = moq_net::track::Info::default()
		.with_priority(PRIORITY.text)
		.with_timescale(moq_net::Timescale::MICRO)
		.with_max_age(Some(MAX_AGE));
	match format {
		DataFormat::Json => info.with_compression(moq_net::track::Compression::Deflate),
		DataFormat::Cdr => info,
	}
}

/// What the frame timestamps of a data broadcast count from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stamps {
	/// The publisher's monotonic clock, at the time each message is sent.
	SendTime,
	/// The capture time of the first message.
	CaptureTime,
}

/// One message received from a data broadcast.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct DataMessage {
	/// Frame timestamp: relative to the start of the broadcast for messages published with
	/// [`DataPublisher::publish_at`], otherwise the send time on the publisher's monotonic clock.
	/// Only differences are meaningful. Zero when the publisher sent no time (a peer older than
	/// moq-lite-07).
	pub timestamp: Duration,
	/// When the message was captured, from [`DataPublisher::publish_at`] (in the publisher's
	/// clock), or `None` if the publisher didn't say.
	pub capture_time: Option<Duration>,
	/// The serialized message, in the track's [`DataFormat`].
	pub payload: Bytes,
}

/// Reads the messages of one data track.
///
/// For [`DataMode::Snapshot`] tracks it always jumps to the newest message, so a slow
/// reader stays at the live edge; [`DataMode::Stream`] tracks are read in order.
pub struct DataSubscriber {
	reader: TrackReader,
	settings: DataSettings,
}

impl DataSubscriber {
	pub(crate) fn new(reader: TrackReader, settings: DataSettings) -> Self {
		Self { reader, settings }
	}

	/// Format, mode and ROS type announced in the catalog.
	pub fn settings(&self) -> &DataSettings {
		&self.settings
	}

	/// Next message, or `None` once the broadcast ends.
	pub async fn next_message(&mut self) -> Result<Option<DataMessage>> {
		let frame = self.reader.next_frame().await?;
		Ok(frame.map(|frame| {
			// A peer before moq-lite-07 delivers the frame without its time.
			let timestamp = Duration::try_from(frame.timestamp).ok();
			DataMessage {
				timestamp: timestamp.unwrap_or_default(),
				capture_time: timestamp.and_then(|timestamp| self.reader.catalog().capture_time(timestamp)),
				payload: frame.payload,
			}
		}))
	}
}

#[cfg(test)]
mod tests {
	use super::*;

	#[test]
	fn names_round_trip() {
		for format in [DataFormat::Json, DataFormat::Cdr] {
			assert_eq!(format.to_string().parse::<DataFormat>().unwrap(), format);
		}
		for mode in [DataMode::Snapshot, DataMode::Stream] {
			assert_eq!(mode.to_string().parse::<DataMode>().unwrap(), mode);
		}
		assert_eq!("JSON".parse::<DataFormat>().unwrap(), DataFormat::Json);
		assert!(matches!("xml".parse::<DataFormat>(), Err(Error::InvalidSettings(_))));
		assert!(matches!("log".parse::<DataMode>(), Err(Error::InvalidSettings(_))));
	}

	fn settings(format: DataFormat, mode: DataMode, ros_type: Option<&str>) -> DataSettings {
		DataSettings {
			format,
			mode,
			ros_type: ros_type.map(String::from),
		}
	}

	#[test]
	fn only_json_is_compressed() {
		use moq_net::track::Compression;
		assert_eq!(track_info(DataFormat::Json).compression, Compression::Deflate);
		assert_eq!(track_info(DataFormat::Cdr).compression, Compression::None);
	}

	/// A broadcast is stamped with send times or capture times, whichever its first message uses.
	#[tokio::test]
	async fn send_and_capture_times_do_not_mix() {
		let origin = moq_tokio::origin::spawn();
		let new =
			|name| DataPublisher::new(&origin, name, settings(DataFormat::Json, DataMode::Snapshot, None)).unwrap();

		let mut sent = new("sent");
		sent.publish("0").unwrap();
		let err = sent.publish_at(Duration::from_secs(1), "1").unwrap_err();
		assert!(matches!(err, Error::InvalidSettings(_)), "{err}");
		// The refused message changed nothing: no capture origin was announced.
		assert_eq!(sent.section.capture_origin, None);
		sent.publish("2").unwrap();

		let mut captured = new("captured");
		captured.publish_at(Duration::from_secs(1), "0").unwrap();
		let err = captured.publish("1").unwrap_err();
		assert!(matches!(err, Error::InvalidSettings(_)), "{err}");
		captured.publish_at(Duration::from_secs(2), "2").unwrap();
	}

	/// A stream track outgrowing moqros's group limits continues in a new group.
	#[tokio::test]
	async fn stream_continues_past_a_full_group() {
		let origin = moq_tokio::origin::spawn();
		let mut publisher =
			DataPublisher::new(&origin, "log", settings(DataFormat::Json, DataMode::Stream, None)).unwrap();
		let broadcast = origin.consume().request("log", None).await.unwrap();
		let mut track = broadcast
			.track(DATA_TRACK)
			.unwrap()
			.subscribe(moq_net::track::Subscription::default())
			.await
			.unwrap()
			.ordered();

		// Hold the first group before the second exists, as a subscriber that keeps up does.
		publisher.publish("0").unwrap();
		let mut group = track.next_group().await.unwrap().unwrap();
		let count = crate::track::MAX_GROUP_FRAMES + 100;
		for i in 1..count {
			publisher.publish(i.to_string()).unwrap();
		}
		drop(publisher);

		let mut groups = 1;
		let mut received = 0;
		loop {
			while let Some(frame) = group.read_frame().await.unwrap() {
				assert_eq!(frame.payload, received.to_string().as_bytes());
				received += 1;
			}
			// Dropping the publisher ends the track with an error.
			let Ok(Some(next)) = track.next_group().await else {
				break;
			};
			group = next;
			groups += 1;
		}
		assert_eq!((groups, received), (2, count));
	}
}
