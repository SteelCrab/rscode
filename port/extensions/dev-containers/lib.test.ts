import { expect, test } from 'bun:test';
import { decodeAuthority, encodeAuthority, extensionIds, forwardPorts, parseServerPort, parseUpResult } from './lib.js';

test('a folder survives the authority round trip', () => {
	const folder = '/Users/a b/proj+x/å';
	expect(decodeAuthority(encodeAuthority(folder))).toBe(folder);
	expect(() => decodeAuthority('dev-container+zz')).toThrow();
	expect(() => decodeAuthority('ssh-remote+host')).toThrow();
});

test('the up result is the last JSON line, and a failure carries its message', () => {
	const ok = 'noise\n{"outcome":"success","containerId":"abc","remoteUser":"vscode","remoteWorkspaceFolder":"/workspaces/x"}\n';
	expect(parseUpResult(ok)).toEqual({ containerId: 'abc', remoteUser: 'vscode', remoteWorkspaceFolder: '/workspaces/x' });
	expect(() => parseUpResult('{"outcome":"error","message":"no docker"}')).toThrow('no docker');
});

test('reads the port, the forwards and only well formed extension ids', () => {
	expect(parseServerPort('Extension host agent listening on 41235\n')).toBe(41235);
	expect(forwardPorts({ forwardPorts: [3000, 'db:5432', 0, 70000] })).toEqual([3000]);
	expect(extensionIds({ customizations: { vscode: { extensions: ['ms-python.python', '--force', 'a.b; rm -rf /'] } } })).toEqual(['ms-python.python']);
});
