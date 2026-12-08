import { Hang, Net, Signals } from "@moq/watch";
import { useCallback, useEffect, useRef, useState } from "react";
import { DATA_TRACK } from "./classify";
import { useConnection } from "./ConnectionContext";

/** geometry_msgs/msg/Twist in r2r's JSON mapping. */
export interface Twist {
	linear: { x: number; y: number; z: number };
	angular: { x: number; y: number; z: number };
}

export const TWIST_TYPE = "geometry_msgs/msg/Twist";

/** How long the broadcast outlives the stop command it sends last. */
const STOP_GRACE_MS = 300;

const encoder = new TextEncoder();

/** Group starts must strictly increase, so stamp each message at least 1 µs after the last. */
function clock(): () => Net.Time.Timestamp {
	let last = -1;
	return () => {
		last = Math.max(last + 1, Math.round(performance.now() * 1000));
		return Net.Time.Timestamp.fromMicros(last);
	};
}

/** Write `value` as the single JSON frame of a new group of `track`. */
function writeJson(track: Net.Track.Producer, timestamp: Net.Time.Timestamp, value: unknown) {
	track.appendGroup({ payload: encoder.encode(JSON.stringify(value)), timestamp }).finish();
}

export function twist(linear: number, angular: number): Twist {
	// Every field: r2r deserializes the whole message, so a missing one fails on the robot.
	return { linear: { x: linear, y: 0, z: 0 }, angular: { x: 0, y: 0, z: angular } };
}

/**
 * Publish a moqros JSON data broadcast of `Twist` messages, the way `moqros-pub --format json`
 * does: a hang catalog naming the ROS type, and a `data` track with one message per group
 * (snapshot mode), so a subscriber that falls behind jumps to the newest command.
 * `moqros-sub` (or `moqros-bridge --broadcast`) republishes it on ROS.
 *
 * The broadcast goes into the page's shared origin, so the connection announces it to the relay
 * and again after each reconnect. It exists only while `active`: when several pages publish the
 * same name, the relay keeps routing subscribers to the one that announced first, so an idle page
 * must step aside for the one in use. Returns `send`, which is a no-op while not `ready`.
 */
export function useTeleopPublisher(name: string, active: boolean): { send: (message: Twist) => void; ready: boolean } {
	const connection = useConnection();
	const track = useRef<{ producer: Net.Track.Producer; now: () => Net.Time.Timestamp }>(undefined);
	const [ready, setReady] = useState(false);

	useEffect(() => {
		if (!connection || !active) return;
		const effect = new Signals.Effect((effect) => {
			const origin = effect.get(connection.origin);
			if (!origin) return;

			const route = origin.route(Net.Path.from(name), { hidden: true });
			const catalog = route.broadcast.createTrack(Hang.Catalog.TRACK, {
				priority: Hang.Catalog.PRIORITY.catalog,
				timescale: Net.Time.Timescale.MILLI,
			});
			const data = route.broadcast.createTrack(DATA_TRACK, {
				priority: Hang.Catalog.PRIORITY.text,
				timescale: Net.Time.Timescale.MICRO,
			});
			if (!catalog || !data) throw new Error("teleop broadcast tracks already exist");
			// What moqros::DataSettings::from_catalog reads; see crates/moqros/src/data.rs.
			writeJson(catalog, Net.Time.Timestamp.fromMillis(0), {
				json: { tracks: { [DATA_TRACK]: { mode: "snapshot", schema: `ros2:${TWIST_TYPE}`, rosType: TWIST_TYPE } } },
			});
			const current = { producer: data, now: clock() };
			track.current = current;
			route.announce();
			setReady(true);

			effect.cleanup(() => {
				// Leave the robot stopped rather than wait for its own timeout. The stop and the
				// retraction travel on different streams, so close a little later: a subscriber
				// that sees the retraction first would drop the stop. Recreating the route
				// meanwhile is fine; the origin replaces this one, and closing it late doesn't
				// retract its successor.
				writeJson(current.producer, current.now(), twist(0, 0));
				track.current = undefined;
				setReady(false);
				setTimeout(() => route.close(), STOP_GRACE_MS);
			});
		});
		return () => effect.close();
	}, [connection, name, active]);

	const send = useCallback((message: Twist) => {
		const current = track.current;
		if (current) writeJson(current.producer, current.now(), message);
	}, []);

	return { send, ready };
}
