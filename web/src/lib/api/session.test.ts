/**
 * The dev fallback for the API base must be where the API actually listens.
 *
 * It was not: the web app fell back to :8099 while `damd` defaults to :8080, so the two halves of a fresh
 * dev stack could not reach each other out of the box. The port is read from the Rust default rather than
 * restated, so moving either one without the other fails here.
 */
import { describe, expect, it } from 'vitest';
import { readFileSync } from 'node:fs';
import { DEFAULT_BASE } from './session.svelte';

/** `port: N` inside `impl Default for ServerConfig`, in `dam-core`'s config. */
function apiDefaultPort(): number {
	const source = readFileSync(
		new URL('../../../../crates/dam-core/src/config.rs', import.meta.url),
		'utf8'
	);
	const block = source.slice(source.indexOf('impl Default for ServerConfig'));
	const port = /\bport:\s*(\d+)/.exec(block)?.[1];
	if (!port) throw new Error('no `port:` in ServerConfig::default; has the config moved?');
	return Number(port);
}

describe('the API base', () => {
	it('falls back to the port the API listens on by default', () => {
		// Outside a browser (SSR, and this test) there is no `window`, so this is the dev fallback.
		expect(DEFAULT_BASE).toBe(`http://127.0.0.1:${apiDefaultPort()}`);
	});

	it('reads the Rust default it is compared with', () => {
		// Stated as well as derived, so a regex that stopped matching the Rust source cannot pass vacuously.
		expect(apiDefaultPort()).toBe(8080);
	});
});
