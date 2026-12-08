import { Hang, Net, Player, Signals } from "@moq/watch";
import { type ReactNode, useEffect, useRef, useState } from "react";
import { useConnection } from "../moq/ConnectionContext";
import { useOptionalValue } from "../moq/useSignal";
import { Panel } from "./Panel";

/** Frames per second from the decoder's running frame count. */
function useFps(player: Player | undefined): number {
	const [fps, setFps] = useState(0);
	useEffect(() => {
		if (!player) return;
		let last = player.video.out.stats.peek()?.frames ?? 0;
		const timer = setInterval(() => {
			const count = player.video.out.stats.peek()?.frames ?? 0;
			setFps(Math.max(0, count - last));
			last = count;
		}, 1000);
		return () => clearInterval(timer);
	}, [player]);
	return fps;
}

/** How long the last latency stays shown without new samples, so slow cameras don't flicker. */
const LATENCY_HOLD_MS = 3000;

function median(values: number[]): number {
	const sorted = [...values].sort((a, b) => a - b);
	const mid = Math.floor(sorted.length / 2);
	return sorted.length % 2 ? sorted[mid] : (sorted[mid - 1] + sorted[mid]) / 2;
}

/**
 * Glass-to-glass latency in ms: now minus the capture time of each painted frame, as the median
 * over the last second. The median ignores the odd frame paired with the wrong catalog while a
 * restarted publisher's new catalog arrives. Undefined when the catalog has no wall clock (e.g.
 * sim time) or nothing was painted for a while.
 */
function useLatency(player: Player | undefined): number | undefined {
	const [latency, setLatency] = useState<number>();
	useEffect(() => {
		if (!player) return;
		let samples: number[] = [];
		let lastSample = 0;
		const unsubscribe = player.renderer.out.timestamp.subscribe(() => {
			const pts = player.renderer.out.timestamp.peek();
			// The publisher only sets `clock` when its capture times are wall-clock times.
			const clock = player.broadcast.out.catalog.peek()?.sync?.clock;
			if (pts === undefined || !clock) return;
			let captured: number;
			try {
				captured = Hang.Catalog.wallClockTime(clock, Math.round(pts.asMicros()), 1_000_000).asUnixMillis();
			} catch {
				return;
			}
			lastSample = performance.now();
			samples.push(Date.now() - captured);
		});
		const timer = setInterval(() => {
			if (samples.length > 0) setLatency(median(samples));
			else if (performance.now() - lastSample > LATENCY_HOLD_MS) setLatency(undefined);
			samples = [];
		}, 1000);
		return () => {
			unsubscribe();
			clearInterval(timer);
			setLatency(undefined);
		};
	}, [player]);
	return latency;
}

/** Short name of a WebCodecs codec string, e.g. `AV1` for `av01.0.05M.08`. */
function codecName(codec: string): string {
	const prefixes: [string, string][] = [
		["av01", "AV1"],
		["avc1", "H.264"],
		["avc3", "H.264"],
		["hev1", "H.265"],
		["hvc1", "H.265"],
		["vp09", "VP9"],
		["vp8", "VP8"],
	];
	return prefixes.find(([prefix]) => codec.startsWith(prefix))?.[1] ?? codec;
}

/** Plays one hang video broadcast into a canvas, on the page's shared connection. */
export function VideoPanel({ name, onClose }: { name: string; onClose: () => void }) {
	const connection = useConnection();
	const canvas = useRef<HTMLCanvasElement>(null);
	const [player, setPlayer] = useState<Player>();
	const [paused] = useState(() => new Signals.Signal(false));

	useEffect(() => {
		if (!connection || !canvas.current) return;
		const player = new Player({
			origin: connection.origin,
			name: Net.Path.from(name),
			enabled: true,
			follow: true,
			// moqros publishes a hang catalog without the ".hang" name suffix.
			catalogFormat: "hang",
			paused,
			// Robot video: paint each frame as soon as it decodes. There's no audio to sync with.
			delay: "instant",
			video: {
				canvas: canvas.current,
				// Stop downloading while the panel is scrolled away or the tab is hidden.
				visible: "100px",
			},
			audio: { muted: true },
		});
		setPlayer(player);
		return () => {
			player.close();
			setPlayer(undefined);
		};
	}, [connection, name, paused]);

	const status = useOptionalValue(player?.broadcast.out.status);
	const display = useOptionalValue(player?.video.out.display);
	const stalled = useOptionalValue(player?.video.out.stalled);
	const isPaused = useOptionalValue(paused);
	// The rendition being played; its codec string can change when the publisher restarts.
	const config = useOptionalValue(player?.video.source.out.config);
	const fps = useFps(player);
	const latency = useLatency(player);

	let line: ReactNode;
	if (!connection) line = "invalid relay URL";
	else if (status !== "live") line = status === "loading" ? "loading the catalog…" : "waiting for the broadcast…";
	else if (!display) line = "waiting for a keyframe…";
	else
		line = (
			<>
				{display.width}×{display.height}
				{config && (
					<>
						{" · "}
						<span title={config.codec}>{codecName(config.codec)}</span>
					</>
				)}
				{` · ${fps} fps`}
				{latency !== undefined && (
					<>
						{" · "}
						<span title="Now minus the capture time of the painted frame. Includes any offset between the publisher's clock and this machine's, so keep both synchronized (e.g. NTP). Meaningless for replayed stamps (e.g. a rosbag).">
							latency {Math.round(latency)} ms
						</span>
					</>
				)}
				{stalled && " · stalled"}
			</>
		);

	return (
		<Panel
			name={name}
			kind="video"
			status={line}
			onClose={onClose}
			tools={
				<button type="button" onClick={() => paused.update((value) => !value)}>
					{isPaused ? "Play" : "Pause"}
				</button>
			}
		>
			<canvas ref={canvas} style={display && { aspectRatio: `${display.width} / ${display.height}` }} />
		</Panel>
	);
}
