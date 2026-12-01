// Testes da conferência de assinatura que a ponte para o app novo usa antes de rodar o
// instalador como administrador (src/main/assinatura-minisign.js).
// O fixture foi assinado com a chave do atualizador do Tauri (`tauri signer sign`).

const assert = require('assert');
const fs = require('fs');
const path = require('path');
const { assinaturaValida } = require('./src/main/assinatura-minisign');

const arquivo = fs.readFileSync(path.join(__dirname, 'test-fixtures', 'assinado.txt'));
const sig = fs.readFileSync(path.join(__dirname, 'test-fixtures', 'assinado.txt.sig'), 'utf8').trim();

assert.strictEqual(assinaturaValida(arquivo, sig), true, 'o arquivo original tem que passar');

const adulterado = Buffer.from(arquivo);
adulterado[0] ^= 1;
assert.strictEqual(assinaturaValida(adulterado, sig), false, 'um byte trocado tem que reprovar');

assert.strictEqual(assinaturaValida(arquivo, ''), false, 'sem assinatura reprova');
assert.strictEqual(assinaturaValida(arquivo, 'bGl4bw=='), false, 'assinatura quebrada reprova');

// Comentário confiável trocado: a assinatura do arquivo ainda bate, a global não.
const linhas = Buffer.from(sig, 'base64').toString('utf8').split('\n');
linhas[2] = 'trusted comment: outro';
const comComentarioTrocado = Buffer.from(linhas.join('\n'), 'utf8').toString('base64');
assert.strictEqual(assinaturaValida(arquivo, comComentarioTrocado), false, 'comentário trocado reprova');

console.log('assinatura: 5 de 5 ok');
