#!/usr/bin/env node
'use strict';

const { runCli } = require('../lib/bootstrap');

runCli(process.argv.slice(2)).then((code) => {
  process.exitCode = code;
}).catch((error) => {
  console.error(`video-prompting: ${error.message}`);
  process.exitCode = 1;
});
