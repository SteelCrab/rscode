import { expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { dirname, join } from 'node:path';

// open-remote-ssh downloads the server of the app's `vscode.version` (main.rs `version_for_quality`), so build-reh
// refuses to name one of another version, before it builds anything.
test('a VERSION other than the app version is refused', () => {
	// A target dir of its own and a PATH with bun only: were the version let through, the build stops at its rsync.
	const target = mkdtempSync(join(tmpdir(), 'build-reh-test-'));
	writeFileSync(join(target, 'package.json'), JSON.stringify({ version: '1.151.0' }));
	const run = Bun.spawnSync([process.execPath, join(import.meta.dir, 'build-reh')], { env: { PATH: dirname(process.execPath), CARGO_TARGET_DIR: target, VSCODE_SRC: target, VERSION: '1.148.9' } });
	rmSync(target, { recursive: true });
	expect(run.stderr.toString()).toContain("VERSION 1.148.9 is not the app's vscode.version 1.151.0");
	expect(run.exitCode).toBe(2);
});
