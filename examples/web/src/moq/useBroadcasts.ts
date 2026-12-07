import { useEffect, useState } from "react";
import { useConnection } from "./ConnectionContext";
import { useOptionalValue } from "./useSignal";

/** Names of the broadcasts the relay currently announces, sorted. */
export function useBroadcasts(): string[] {
	const connection = useConnection();
	const origin = useOptionalValue(connection?.origin);
	const [names, setNames] = useState<string[]>([]);

	useEffect(() => {
		setNames([]);
		if (!origin) return;
		const announced = origin.announced();
		const present = new Set<string>();
		(async () => {
			for (let event; (event = await announced.next()); ) {
				const name = String(event.prefix);
				if (event.kind === "present") present.add(name);
				else present.delete(name);
				setNames([...present].sort());
			}
		})().catch(() => {});
		return () => announced.close();
	}, [origin]);

	return names;
}
