#!/usr/bin/env node
'use strict';

const { spawn } = require('node:child_process');
const { constants } = require('node:os');
const platform = process.platform + '-' + process.arch;
const name = '@qulight/cli-' + platform;
const exe = process.platform === 'win32' ? 'qulight.exe' : 'qulight';
let binary;
try {
  binary = require.resolve(name + '/bin/' + exe);
} catch {
  console.error('Qulight could not find ' + name + '. Install @qulight/cli with optional dependencies enabled on a supported platform. See https://qulight.dev/install/.');
  process.exit(1);
}

const args = process.argv.slice(2);
// Replace Node where possible so a long-running server only needs its native process.
if (process.platform !== 'win32' && typeof process.execve === 'function') {
  process.execve(binary, [binary, ...args], process.env);
} else {
  const child = spawn(binary, args, { stdio: 'inherit' });
  for (const signal of ['SIGINT', 'SIGTERM', 'SIGHUP']) {
    process.on(signal, () => {
      // The Windows console already delivers Ctrl+C to the foreground child.
      if (process.platform !== 'win32' || signal !== 'SIGINT') child.kill(signal);
    });
  }
  child.once('error', err => {
    console.error('Cannot start Qulight: ' + err.message);
    process.exitCode = 1;
  });
  child.once('exit', (code, signal) => {
    process.exitCode = code ?? (128 + constants.signals[signal]);
  });
}
