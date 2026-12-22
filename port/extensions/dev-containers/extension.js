'use strict';
const crypto = require('node:crypto');
const vscode = require('vscode');
const lib = require('./lib');
const container = require('./container');
const { product: readProduct } = require('./product');

function activate(context) {
	const output = vscode.window.createOutputChannel('Dev Containers');
	const log = text => output.append(text);
	context.subscriptions.push(output);

	context.subscriptions.push(vscode.commands.registerCommand('devContainers.reopenInContainer', async () => {
		const folder = vscode.workspace.workspaceFolders?.[0];
		if (folder?.uri.scheme !== 'file') {
			return;
		}
		if (!await approve(context, folder.uri.fsPath)) {
			return;
		}
		const authority = lib.encodeAuthority(folder.uri.fsPath);
		const workspace = await up(folder.uri.fsPath, log);
		const target = vscode.Uri.from({ scheme: 'vscode-remote', authority, path: workspace.remoteWorkspaceFolder });
		await vscode.commands.executeCommand('vscode.openFolder', target, { forceReuseWindow: true });
	}));

	// A reconnect asks again: a live proxy answers without another `devcontainer up`.
	const resolved = new Map();
	context.subscriptions.push(vscode.workspace.registerRemoteAuthorityResolver('dev-container', {
		async resolve(authority) {
			try {
				const cached = resolved.get(authority);
				if (cached && await container.answers(cached.port)) {
					return cached.result;
				}
				cached?.dispose();
				const next = await resolve(context, authority, log);
				resolved.set(authority, next);
				return next.result;
			} catch (error) {
				output.show(true);
				log(`\n${error.stack ?? error}\n`);
				throw vscode.RemoteAuthorityResolverError.NotAvailable(String(error.message ?? error), false);
			}
		},
	}));

	context.subscriptions.push(vscode.workspace.registerResourceLabelFormatter({
		scheme: 'vscode-remote',
		authority: 'dev-container+*',
		formatting: { label: '${path}', separator: '/', tildify: true, workspaceSuffix: 'Dev Container' },
	}));
}

/** `devcontainer up` starts or reuses the folder's container and runs its lifecycle commands. */
async function up(folder, log) {
	const [command, ...prefix] = vscode.workspace.getConfiguration('devContainers').get('cliCommand');
	const stdout = await container.run(command, [...prefix, 'up', '--workspace-folder', folder, '--include-configuration', '--include-merged-configuration'], { log });
	const line = stdout.trim().split('\n').reverse().find(text => text.startsWith('{'));
	return { ...lib.parseUpResult(stdout), configuration: JSON.parse(line).configuration };
}

/** devcontainer.json runs commands on this machine, and a `vscode-remote` uri reaches the resolver without a trust prompt. */
async function approve(context, folder) {
	const approved = context.globalState.get('approvedFolders', []);
	if (approved.includes(folder)) {
		return true;
	}
	const allow = 'Open in Container';
	const answer = await vscode.window.showWarningMessage(`Run the dev container of ${folder}?`,
		{ modal: true, detail: 'Its devcontainer.json can run commands on this computer. Continue only if you trust the folder.' }, allow);
	if (answer !== allow) {
		return false;
	}
	await context.globalState.update('approvedFolders', [...approved, folder]);
	return true;
}

async function resolve(context, authority, log) {
	const folder = lib.decodeAuthority(authority);
	if (!await approve(context, folder)) {
		throw new Error(`not allowed to run the dev container of ${folder}`);
	}
	const workspace = await up(folder, log);
	const { containerId, remoteUser: user, configuration } = workspace;
	const product = readProduct(vscode.env.appRoot, __dirname);
	const version = `${vscode.version}.${product.release}`;
	const dir = await container.installServer({
		containerId, user, commit: product.commit, log,
		archive: vscode.workspace.getConfiguration('devContainers').get('serverArchive'),
		url: arch => product.serverDownloadUrlTemplate
			.replaceAll('${version}', vscode.version).replaceAll('${release}', String(product.release))
			.replaceAll('${os}', 'linux').replaceAll('${arch}', arch),
	});
	log(`\nserver ${version} at ${dir}\n`);

	for (const id of lib.extensionIds(configuration)) {
		// One extension that the gallery lacks must not keep the folder from opening.
		await container.exec(containerId, user, '"$1/bin/rscode-server" --accept-server-license-terms --install-extension "$2"', [dir, id], { log })
			.catch(error => log(`\n${id}: ${error.message}\n`));
	}

	const { port: remotePort, token } = await container.startServer({ containerId, user, dir, token: crypto.randomBytes(32).toString('hex') });
	const node = `${dir}/node`;
	const proxies = [await container.proxy({ containerId, node, remotePort })];
	const server = proxies[0];
	for (const port of lib.forwardPorts(configuration)) {
		try {
			proxies.push(await container.proxy({ containerId, node, remotePort: port, localPort: port }));
		} catch (error) {
			log(`\nport ${port} not forwarded: ${error.message}\n`);
		}
	}
	const dispose = () => proxies.splice(0).forEach(proxy => proxy.dispose());
	context.subscriptions.push({ dispose });
	return { port: server.port, dispose, result: new vscode.ResolvedAuthority('127.0.0.1', server.port, token) };
}

module.exports = { activate };
