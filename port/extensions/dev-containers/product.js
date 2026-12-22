'use strict';
const { execFileSync } = require('node:child_process');
const { readFileSync } = require('node:fs');
const path = require('node:path');

const read = file => JSON.parse(readFileSync(file, 'utf8'));

/** A packaged app's product.json has every field. A checkout's appRoot is upstream/, which has none of the port's. */
function product(appRoot, extensionDir) {
	const merged = read(path.join(appRoot, 'product.json'));
	if (merged.commit && merged.serverDownloadUrlTemplate) {
		return merged;
	}
	const root = path.join(extensionDir, '../../..');
	const commit = execFileSync('git', ['rev-parse', 'HEAD'], { cwd: root, encoding: 'utf8' }).trim();
	return { ...merged, ...read(path.join(root, 'port/product.json')), commit };
}

module.exports = { product };
