'use strict';
const { spawn } = require('node:child_process');
const { createReadStream } = require('node:fs');
const net = require('node:net');
const { Readable } = require('node:stream');
const { parseServerPort } = require('./lib');

/** Runs a command without a host shell, so nothing from the workspace is interpreted. */
function run(command, args, { input, log } = {}) {
	return new Promise((resolve, reject) => {
		const child = spawn(command, args, { stdio: [input ? 'pipe' : 'ignore', 'pipe', 'pipe'] });
		let stdout = '';
		let stderr = '';
		child.stdout.on('data', data => { stdout += data; });
		child.stderr.on('data', data => { stderr += data; log?.(String(data)); });
		child.on('error', reject);
		child.on('close', code => code === 0 ? resolve(stdout) : reject(new Error(`${command} ${args[0]} exited with ${code}: ${stderr.slice(-2000)}`)));
		if (input) {
			input.on('error', reject);
			// The child may exit before it has read everything; its exit code reports that.
			child.stdin.on('error', () => { });
			input.pipe(child.stdin);
		}
	});
}

const exec = (containerId, user, script, args = [], options) =>
	run('docker', ['exec', ...(options?.input ? ['-i'] : []), ...(user ? ['-u', user] : []), containerId, 'sh', '-c', script, 'sh', ...args], options);

/** Installs the server of `commit` once per container. */
async function installServer({ containerId, user, commit, archive, url, log }) {
	const dir = (await exec(containerId, user, 'printf %s "$HOME/.rscode-server/bin/$1"', [commit])).trim();
	const installed = await exec(containerId, user, 'test -x "$1/bin/rscode-server" && echo yes || true', [dir]);
	if (installed.trim() === 'yes') {
		return dir;
	}
	// Unpacked beside the target and renamed, so an interrupted install never looks complete.
	const unpack = 'rm -rf "$1.tmp" && mkdir -p "$1.tmp" && tar -xzf - -C "$1.tmp" --strip-components 1 && rm -rf "$1" && mv "$1.tmp" "$1"';
	if (archive) {
		await exec(containerId, user, unpack, [dir], { input: createReadStream(archive), log });
	} else {
		const arch = (await exec(containerId, user, 'uname -m')).trim() === 'aarch64' ? 'arm64' : 'x64';
		await exec(containerId, user, 'mkdir -p "$(dirname "$1")" && curl -fsSL "$2" -o "$1.tar.gz" && rm -rf "$1.tmp" && mkdir "$1.tmp" && tar -xzf "$1.tar.gz" -C "$1.tmp" --strip-components 1 && rm -rf "$1" && mv "$1.tmp" "$1" && rm "$1.tar.gz"', [dir, url(arch)], { log });
	}
	return dir;
}

/** Returns the port and token of the container's server, starting one only when none is alive. */
async function startServer({ containerId, user, dir, token }) {
	const tokenFile = `${dir}/token`;
	const logFile = `${dir}/server.log`;
	const pidFile = `${dir}/server.pid`;
	const state = () => exec(containerId, user, 'cat "$1" 2>/dev/null || true', [logFile]).then(parseServerPort);
	// The pid file outlives a container restart, and the pid may belong to another process by then.
	const alive = (await exec(containerId, user, 'tr "\\0" " " < "/proc/$(cat "$1" 2>/dev/null)/cmdline" 2>/dev/null | grep -qF -- "$2" && echo yes || true', [pidFile, tokenFile])).trim() === 'yes';
	if (alive) {
		const port = await state();
		if (port) {
			return { port, token: (await exec(containerId, user, 'cat "$1"', [tokenFile])).trim() };
		}
	}
	// The token goes through stdin into a private file, never into a process list.
	await exec(containerId, user, 'umask 077 && cat > "$1"', [tokenFile], { input: Readable.from([token]) });
	await exec(containerId, user,
		'nohup "$1/bin/rscode-server" --host 127.0.0.1 --port 0 --connection-token-file "$2" --accept-server-license-terms > "$3" 2>&1 & echo $! > "$4"',
		[dir, tokenFile, logFile, pidFile]);
	for (let attempt = 0; attempt < 60; attempt++) {
		const port = await state();
		if (port) {
			return { port, token };
		}
		await new Promise(resolve => setTimeout(resolve, 500));
	}
	throw new Error(`the server did not start, see ${logFile} in the container`);
}

// Runs inside the container with the server's node, so the image needs no socat or nc.
const PIPE = 'const s=require("net").connect(Number(process.argv[1]),"127.0.0.1");process.stdin.pipe(s);s.pipe(process.stdout);s.on("error",()=>process.exit(1));s.on("close",()=>process.exit(0))';

/** A 127.0.0.1 listener that reaches a port of the container through `docker exec`. */
function proxy({ containerId, node, remotePort, localPort = 0 }) {
	const children = new Set();
	const sockets = new Set();
	const server = net.createServer(socket => {
		const child = spawn('docker', ['exec', '-i', containerId, node, '-e', PIPE, String(remotePort)], { stdio: ['pipe', 'pipe', 'ignore'] });
		children.add(child);
		sockets.add(socket);
		socket.pipe(child.stdin);
		child.stdout.pipe(socket);
		child.stdin.on('error', () => socket.destroy());
		child.on('error', () => socket.destroy());
		child.on('close', () => { children.delete(child); socket.end(); });
		socket.on('error', () => child.kill());
		socket.on('close', () => { sockets.delete(socket); child.kill(); });
	});
	return new Promise((resolve, reject) => {
		server.once('error', reject);
		server.listen(localPort, '127.0.0.1', () => resolve({
			port: server.address().port,
			dispose() {
				server.close();
				sockets.forEach(socket => socket.destroy());
				children.forEach(child => child.kill());
			},
		}));
	});
}

/** Whether the proxy still listens. */
function answers(port) {
	return new Promise(resolve => {
		const socket = net.connect(port, '127.0.0.1', () => { socket.destroy(); resolve(true); });
		socket.on('error', () => resolve(false));
	});
}

module.exports = { run, exec, installServer, startServer, proxy, answers };
