/**
 * BLAKE2b-512 em JavaScript puro.
 *
 * POR QUE EXISTE: a assinatura do atualizador do Tauri (minisign "ED") assina o BLAKE2b-512 do
 * arquivo. O Node comum tem `crypto.createHash('blake2b512')`, mas o Electron troca o OpenSSL
 * pelo BoringSSL, que não tem — e a ponte para o app novo falhava com "Digest method not
 * supported" só no app instalado (medido em 01/12/2026). O teste compara com o do Node.
 *
 * Inteiros de 64 bits como pares de 32 (parte baixa, parte alta), no desenho de RFC 7693.
 */

const IV = new Uint32Array([
  0xf3bcc908, 0x6a09e667, 0x84caa73b, 0xbb67ae85, 0xfe94f82b, 0x3c6ef372, 0x5f1d36f1, 0xa54ff53a,
  0xade682d1, 0x510e527f, 0x2b3e6c1f, 0x9b05688c, 0xfb41bd6b, 0x1f83d9ab, 0x137e2179, 0x5be0cd19,
]);

const SIGMA = [
  [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
  [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
  [11, 8, 12, 0, 5, 2, 15, 13, 10, 14, 3, 6, 7, 1, 9, 4],
  [7, 9, 3, 1, 13, 12, 11, 14, 2, 6, 5, 10, 4, 0, 15, 8],
  [9, 0, 5, 7, 2, 4, 10, 15, 14, 1, 11, 12, 6, 8, 3, 13],
  [2, 12, 6, 10, 0, 11, 8, 3, 4, 13, 7, 5, 15, 14, 1, 9],
  [12, 5, 1, 15, 14, 13, 4, 10, 0, 7, 6, 3, 9, 2, 8, 11],
  [13, 11, 7, 14, 12, 1, 3, 9, 5, 0, 15, 4, 8, 6, 2, 10],
  [6, 15, 14, 9, 11, 3, 0, 8, 12, 2, 13, 7, 1, 4, 10, 5],
  [10, 2, 8, 4, 7, 6, 1, 5, 15, 11, 9, 14, 3, 12, 13, 0],
  [0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15],
  [14, 10, 4, 8, 9, 15, 13, 6, 1, 12, 0, 2, 11, 7, 5, 3],
].map((linha) => linha.map((i) => i * 2));

const v = new Uint32Array(32);
const m = new Uint32Array(32);

// v[a] += v[b]  (64 bits)
function somaVV(a, b) {
  const baixo = v[a] + v[b];
  let alto = v[a + 1] + v[b + 1];
  if (baixo >= 0x100000000) alto++;
  v[a] = baixo;
  v[a + 1] = alto;
}

// v[a] += (alto:baixo)  (64 bits)
function somaVM(a, baixoM, altoM) {
  const baixo = v[a] + baixoM;
  let alto = v[a + 1] + altoM;
  if (baixo >= 0x100000000) alto++;
  v[a] = baixo;
  v[a + 1] = alto;
}

function G(a, b, c, d, ix, iy) {
  somaVV(a, b);
  somaVM(a, m[ix], m[ix + 1]);
  let x0 = v[d] ^ v[a];
  let x1 = v[d + 1] ^ v[a + 1];
  v[d] = x1; // gira 32
  v[d + 1] = x0;

  somaVV(c, d);
  x0 = v[b] ^ v[c];
  x1 = v[b + 1] ^ v[c + 1];
  v[b] = (x0 >>> 24) ^ (x1 << 8); // gira 24
  v[b + 1] = (x1 >>> 24) ^ (x0 << 8);

  somaVV(a, b);
  somaVM(a, m[iy], m[iy + 1]);
  x0 = v[d] ^ v[a];
  x1 = v[d + 1] ^ v[a + 1];
  v[d] = (x0 >>> 16) ^ (x1 << 16); // gira 16
  v[d + 1] = (x1 >>> 16) ^ (x0 << 16);

  somaVV(c, d);
  x0 = v[b] ^ v[c];
  x1 = v[b + 1] ^ v[c + 1];
  v[b] = (x1 >>> 31) ^ (x0 << 1); // gira 63
  v[b + 1] = (x0 >>> 31) ^ (x1 << 1);
}

function comprimir(h, bloco, contador, ultimo) {
  for (let i = 0; i < 16; i++) {
    v[i] = h[i];
    v[i + 16] = IV[i];
  }
  v[24] ^= contador % 0x100000000;
  v[25] ^= Math.floor(contador / 0x100000000);
  if (ultimo) {
    v[28] = ~v[28];
    v[29] = ~v[29];
  }
  for (let i = 0; i < 32; i++) {
    const p = i * 4;
    m[i] = (bloco[p] | (bloco[p + 1] << 8) | (bloco[p + 2] << 16) | (bloco[p + 3] << 24)) >>> 0;
  }
  for (let r = 0; r < 12; r++) {
    const s = SIGMA[r];
    G(0, 8, 16, 24, s[0], s[1]);
    G(2, 10, 18, 26, s[2], s[3]);
    G(4, 12, 20, 28, s[4], s[5]);
    G(6, 14, 22, 30, s[6], s[7]);
    G(0, 10, 20, 30, s[8], s[9]);
    G(2, 12, 22, 24, s[10], s[11]);
    G(4, 14, 16, 26, s[12], s[13]);
    G(6, 8, 18, 28, s[14], s[15]);
  }
  for (let i = 0; i < 16; i++) h[i] = h[i] ^ v[i] ^ v[i + 16];
}

/** BLAKE2b com saída de 64 bytes e sem chave. `dados`: Buffer ou Uint8Array. */
function blake2b512(dados) {
  const h = new Uint32Array(IV);
  h[0] ^= 0x01010040; // profundidade 1, leque 1, sem chave, 64 bytes de saída

  const bloco = new Uint8Array(128);
  let contador = 0;
  let pos = 0;
  // O último bloco (mesmo cheio) é comprimido com a marca de fim; por isso o laço deixa sobrar.
  while (dados.length - pos > 128) {
    contador += 128;
    comprimir(h, dados.subarray(pos, pos + 128), contador, false);
    pos += 128;
  }
  const resto = dados.length - pos;
  bloco.set(dados.subarray(pos));
  contador += resto;
  comprimir(h, bloco, contador, true);

  const saida = Buffer.alloc(64);
  for (let i = 0; i < 16; i++) saida.writeUInt32LE(h[i], i * 4);
  return saida;
}

module.exports = { blake2b512 };
