'use strict';
const PREFIX = 'dev-container+';

/** The authority carries the host folder, hex encoded so that it survives a URI. */
function encodeAuthority(folder) {
	return PREFIX + Buffer.from(folder, 'utf8').toString('hex');
}

function decodeAuthority(authority) {
	const hex = authority.startsWith(PREFIX) ? authority.slice(PREFIX.length) : '';
	if (!hex || hex.length % 2 || !/^[0-9a-f]+$/.test(hex)) {
		throw new Error(`not a dev container authority: ${authority}`);
	}
	return Buffer.from(hex, 'hex').toString('utf8');
}

/** `devcontainer up` logs to stderr and prints one JSON result line on stdout. */
function parseUpResult(stdout) {
	const line = stdout.trim().split('\n').reverse().find(text => text.startsWith('{'));
	const result = line ? JSON.parse(line) : undefined;
	if (result?.outcome !== 'success') {
		throw new Error(result?.message || result?.description || 'devcontainer up printed no result');
	}
	const { containerId, remoteUser, remoteWorkspaceFolder } = result;
	return { containerId, remoteUser, remoteWorkspaceFolder };
}

function parseServerPort(log) {
	const match = /Extension host agent listening on (\d+)/.exec(log);
	return match ? Number(match[1]) : undefined;
}

/** Only plain numbers: a "service:port" entry names another container, which this proxy cannot reach. */
function forwardPorts(configuration) {
	return (configuration?.forwardPorts ?? []).filter(port => Number.isInteger(port) && port > 0 && port < 65536);
}

function extensionIds(configuration) {
	const ids = configuration?.customizations?.vscode?.extensions ?? [];
	return ids.filter(id => typeof id === 'string' && /^[\w-]+\.[\w-]+(@[\w.-]+)?$/.test(id));
}

module.exports = { encodeAuthority, decodeAuthority, parseUpResult, parseServerPort, forwardPorts, extensionIds };
