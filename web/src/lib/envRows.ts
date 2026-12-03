import type { EnvVar } from './api.ts';

/** One editable environment variable; `stored*` describe what the server has. */
export type EnvRow = { key: string; value: string; secret: boolean; build: boolean; stored: boolean; storedSecret: boolean };
export type EnvChange = { value?: string; is_secret?: boolean; build?: boolean } | null;

export const envRows = (stored: EnvVar[]): EnvRow[] =>
	stored.map((e) => ({ key: e.key, value: e.value ?? '', secret: e.is_secret, build: e.build, stored: true, storedSecret: e.is_secret }));

export const newEnvRow = (key = '', value = '', secret = true): EnvRow => ({ key, value, secret, build: false, stored: false, storedSecret: false });

/** The PATCH body that turns `stored` into `rows`: changed keys only, `null` deletes. */
export function envPatch(stored: EnvVar[], rows: EnvRow[]): Record<string, EnvChange> {
	const byKey = new Map<string, EnvRow>();
	for (const row of rows) {
		const key = row.key.trim();
		if (key) byKey.set(key, row);
	}
	const patch: Record<string, EnvChange> = {};
	for (const original of stored) {
		const row = byKey.get(original.key);
		if (!row) {
			patch[original.key] = null;
			continue;
		}
		// A stored secret with an empty field keeps its value; only its build flag can change.
		if (row.storedSecret && row.value === '') {
			if (row.build !== original.build) patch[original.key] = { build: row.build };
			continue;
		}
		if (original.value !== null && original.value === row.value && original.is_secret === row.secret && original.build === row.build) continue;
		patch[original.key] = { value: row.value, is_secret: row.secret, build: row.build };
	}
	for (const [key, row] of byKey) {
		if (!stored.some((original) => original.key === key)) {
			patch[key] = { value: row.value, is_secret: row.secret, build: row.build };
		}
	}
	return patch;
}

/** Secrets newly passed to a Dockerfile build: Docker build args can be read back from the
 * image (`docker history`); Railpack passes them as build secrets instead. */
export function secretsIntoImage(stored: EnvVar[], rows: EnvRow[], buildMethod: string | null): string[] {
	if (buildMethod === 'railpack') return [];
	return rows
		.filter((row) => row.key.trim() && row.secret && row.build)
		.filter((row) => !stored.some((o) => o.key === row.key.trim() && o.build && o.is_secret))
		.map((row) => row.key.trim());
}
