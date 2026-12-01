/**
 * CONFERE A ASSINATURA DO ATUALIZADOR DO TAURI — sem depender do Electron, para ter teste.
 *
 * O `.sig` do Tauri é o base64 de uma assinatura minisign; a chave pública do
 * `tauri.conf.json` é o base64 de uma chave pública minisign. Ed25519, com o arquivo resumido
 * por BLAKE2b-512 antes de assinar quando o algoritmo é "ED".
 */

const crypto = require('crypto');
// Não `crypto.createHash('blake2b512')`: o Electron não tem (ver blake2b.js).
const { blake2b512 } = require('./blake2b');

/** A mesma de `tauri/src-tauri/tauri.conf.json` (plugins.updater.pubkey). Trocar lá = trocar aqui. */
const CHAVE_PUBLICA =
  'dW50cnVzdGVkIGNvbW1lbnQ6IG1pbmlzaWduIHB1YmxpYyBrZXk6IDMzNjNDMTJFMEFBQzIzRTUKUldUbEk2d0tMc0ZqTTVySjBQbGlIdGFkZ3VETHFTaUx4UG1DODdCcjc5eXgyYUV2TThtTC9hR1AK';

function linhas(base64) {
  return Buffer.from(base64, 'base64').toString('utf8').split(/\r?\n/);
}

function chaveEd25519(bruta32) {
  // SPKI de uma chave Ed25519: prefixo fixo + os 32 bytes.
  const prefixo = Buffer.from('302a300506032b6570032100', 'hex');
  return crypto.createPublicKey({ key: Buffer.concat([prefixo, bruta32]), format: 'der', type: 'spki' });
}

/**
 * Confere `arquivo` contra a assinatura `.sig` do Tauri (base64 de uma assinatura minisign).
 * Devolve true só se a assinatura E o comentário confiável baterem com a nossa chave.
 */
function assinaturaValida(conteudo, assinaturaBase64) {
  const pub = Buffer.from(linhas(CHAVE_PUBLICA)[1], 'base64');
  if (pub.length !== 42) return false;
  const idDaChave = pub.subarray(2, 10);
  const chave = chaveEd25519(pub.subarray(10));

  const [, sigLinha, comentarioLinha, globalLinha] = linhas(assinaturaBase64);
  const sig = Buffer.from(sigLinha || '', 'base64');
  if (sig.length !== 74) return false;
  const algoritmo = sig.subarray(0, 2).toString('latin1');
  if (!sig.subarray(2, 10).equals(idDaChave)) return false;
  const assinatura = sig.subarray(10);

  // "ED" = o arquivo foi resumido com BLAKE2b-512 antes de assinar; "Ed" = assinado inteiro.
  const mensagem =
    algoritmo === 'ED'
      ? blake2b512(conteudo)
      : algoritmo === 'Ed'
        ? conteudo
        : null;
  if (!mensagem || !crypto.verify(null, mensagem, chave, assinatura)) return false;

  const prefixo = 'trusted comment: ';
  if (!comentarioLinha || !comentarioLinha.startsWith(prefixo)) return false;
  const comentario = Buffer.from(comentarioLinha.slice(prefixo.length), 'utf8');
  const global = Buffer.from(globalLinha || '', 'base64');
  return crypto.verify(null, Buffer.concat([assinatura, comentario]), chave, global);
}

module.exports = { assinaturaValida, CHAVE_PUBLICA };
