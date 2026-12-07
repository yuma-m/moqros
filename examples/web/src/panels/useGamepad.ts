import { useEffect, useRef, useState } from "react";

export interface GamepadInput {
	/** The connected gamepad, if any. Browsers expose one only after a button press on the page. */
	id: string | undefined;
	/** Left stick up (+) and down (-), in [-1, 1]. */
	linear: number;
	/** Right stick left (+) and right (-), in [-1, 1]. */
	angular: number;
	/** Whether a stop button is held. */
	stop: boolean;
}

const POLL_MS = 50;

/** Stick deflection ignored around the center, as a fraction of full travel. */
export const DEAD_ZONE = 0.15;

const LEFT_Y = 1;
/** The right stick's X axis, in the standard mapping and on most generic USB pads alike. */
const RIGHT_X = 2;
/** The four face buttons (A/B/X/Y or their equivalents). */
const STOP_BUTTONS = [0, 1, 2, 3];

const IDLE: GamepadInput = { id: undefined, linear: 0, angular: 0, stop: false };

/**
 * Reads axis `index` with up and left positive (the API has them negative), scaled to rise from 0
 * at the dead zone's edge and rounded so stick noise doesn't count as a change. An axis counts only
 * once it has been seen at the center, since on some pads the index holds a trigger resting at ±1.
 */
function axis(pad: Gamepad, index: number, centered: Set<number>): number {
	const value = -(pad.axes[index] ?? 0);
	const magnitude = Math.abs(value);
	if (magnitude <= DEAD_ZONE) centered.add(index);
	if (magnitude <= DEAD_ZONE || !centered.has(index)) return 0;
	const scaled = Math.min(1, (magnitude - DEAD_ZONE) / (1 - DEAD_ZONE));
	return Math.round(Math.sign(value) * scaled * 100) / 100 || 0;
}

/**
 * Reads the first connected gamepad while `enabled`: left stick Y and right stick X, past a dead
 * zone. A face button stops, and keeps the sticks at zero until both are back at the center, so a
 * stick still held over doesn't drive off again right away.
 */
export function useGamepad(enabled: boolean): GamepadInput {
	const [input, setInput] = useState<GamepadInput>(IDLE);
	const latched = useRef(false);

	useEffect(() => {
		if (!enabled || !("getGamepads" in navigator)) {
			setInput(IDLE);
			return;
		}
		let id: string | undefined;
		const centered = new Set<number>();
		const poll = () => {
			const pad = Array.from(navigator.getGamepads()).find((pad) => pad?.connected);
			if (pad?.id !== id) {
				id = pad?.id;
				centered.clear();
			}
			let next = IDLE;
			if (pad) {
				let linear = axis(pad, LEFT_Y, centered);
				let angular = axis(pad, RIGHT_X, centered);
				const stop = STOP_BUTTONS.some((index) => pad.buttons[index]?.pressed);
				if (stop) latched.current = true;
				else if (linear === 0 && angular === 0) latched.current = false;
				if (latched.current) linear = angular = 0;
				next = { id: pad.id, linear, angular, stop };
			} else {
				latched.current = false;
			}
			setInput((input) =>
				input.id === next.id &&
				input.linear === next.linear &&
				input.angular === next.angular &&
				input.stop === next.stop
					? input
					: next,
			);
		};
		poll();
		const timer = setInterval(poll, POLL_MS);
		return () => clearInterval(timer);
	}, [enabled]);

	return input;
}
