'use strict';

function setFile(input, text) {
  input.files = [{ size: Buffer.byteLength(text), text: async () => text }];
  return input;
}
function loadRequest(input, request) {
  return setFile(input, JSON.stringify(request)).listeners.change();
}

module.exports = { setFile, loadRequest };
