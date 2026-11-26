#!/usr/bin/env node
/**
 * PUBLICA UMA VERSÃO — e monta à mão os dois manifestos de canal.
 *
 * ── O QUE MUDA EM RELAÇÃO AO ELECTRON ──
 * O electron-builder gera `latest.yml`/`interna.yml` sozinho e sabe subir para o GitHub. O
 * Tauri não gera manifesto nenhum: ele só produz o instalador, o .zip de atualização e a
 * assinatura. Quem escreve o JSON que o app vai consultar somos nós — é este arquivo.
 *
 * O formato é fixo (o plugin do updater espera exatamente isto):
 *   { version, notes, pub_date, platforms: { "windows-x86_64": { signature, url } } }
 *
 * ── NUNCA PUBLICAR SÓ UMA EDIÇÃO ──
 * Cada uma lê o SEU manifesto. Publicar só a pública deixa a interna sem arquivo no canal
 * dela, e ela PARA DE ATUALIZAR EM SILÊNCIO — nenhum erro aparece, o app só nunca mais
 * encontra versão nova. Por isso este script recusa seguir se faltar qualquer artefato.
 */

import { execSync } from "node:child_process";
import { readFileSync, writeFileSync, readdirSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const raiz = join(dirname(fileURLToPath(import.meta.url)), "..");
const saida = join(raiz, "dist-instaladores");
const REPO = "Aryzonna/haxys-flow-windows-app";
const ALVO = "windows-x86_64";

const CANAIS = {
  publica: "latest-tauri.json",
  interna: "interna-tauri.json",
};

function sh(cmd, opcoes = {}) {
  return execSync(cmd, { cwd: raiz, encoding: "utf8", ...opcoes }).trim();
}

function recusarSe(condicao, mensagem) {
  if (condicao) {
    console.error(`\n✖ ${mensagem}`);
    process.exit(1);
  }
}

function artefatos(edicao) {
  const pasta = join(saida, edicao);
  recusarSe(!existsSync(pasta), `não encontrei ${pasta}. Rode 'npm run dist' antes.`);

  const arquivos = readdirSync(pasta);
  const zip = arquivos.find((a) => a.endsWith(".nsis.zip"));
  const sig = arquivos.find((a) => a.endsWith(".nsis.zip.sig"));
  const exe = arquivos.find((a) => a.endsWith(".exe"));

  recusarSe(!zip || !sig || !exe, `edição ${edicao} está incompleta em ${pasta}.`);
  return { pasta, zip, sig, exe };
}

/**
 * O nome do arquivo dentro da release precisa ser único entre as edições — as duas geram
 * `Haxys Flow (Tauri)_x.y.z_x64-setup.exe`, e subir as duas com o mesmo nome faria a segunda
 * substituir a primeira na release.
 */
function nomeNaRelease(edicao, arquivo) {
  return edicao === "publica" ? arquivo : arquivo.replace(/^/, "interna-");
}

function main() {
  const notas = process.argv.includes("--notas")
    ? readFileSync(process.argv[process.argv.indexOf("--notas") + 1], "utf8")
    : "";
  recusarSe(!notas.trim(), "faltou --notas <arquivo.md> — a release precisa dizer o que mudou.");

  const versao = JSON.parse(
    readFileSync(join(raiz, "src-tauri", "tauri.conf.json"), "utf8"),
  ).version;
  const tag = `tauri-v${versao}`;

  recusarSe(sh("git status --porcelain") !== "", "a árvore de trabalho está suja.");
  const local = sh("git rev-parse HEAD");
  const remoto = sh("git rev-parse @{u}");
  recusarSe(local !== remoto, "HEAD e o remoto estão diferentes — dê push antes.");

  const tags = sh(`gh release list --repo ${REPO} --limit 100`);
  recusarSe(tags.includes(tag), `a tag ${tag} já existe na release.`);

  const pacotes = Object.keys(CANAIS).map((edicao) => ({ edicao, ...artefatos(edicao) }));

  // A data é gerada aqui, no momento da publicação — não durante o build, para o manifesto
  // não anunciar uma data anterior à da release.
  const pubDate = new Date().toISOString();

  const paraSubir = [];
  for (const p of pacotes) {
    const assinatura = readFileSync(join(p.pasta, p.sig), "utf8").trim();
    const zipNaRelease = nomeNaRelease(p.edicao, p.zip);

    const manifesto = {
      version: versao,
      notes: notas.trim(),
      pub_date: pubDate,
      platforms: {
        [ALVO]: {
          signature: assinatura,
          url: `https://github.com/${REPO}/releases/download/${tag}/${encodeURIComponent(zipNaRelease)}`,
        },
      },
    };

    const caminho = join(p.pasta, CANAIS[p.edicao]);
    writeFileSync(caminho, JSON.stringify(manifesto, null, 2));

    paraSubir.push(
      `${join(p.pasta, p.exe)}#${nomeNaRelease(p.edicao, p.exe)}`,
      `${join(p.pasta, p.zip)}#${zipNaRelease}`,
      `${caminho}#${CANAIS[p.edicao]}`,
    );
  }

  console.log(`Publicando ${tag} com ${paraSubir.length} arquivos…`);
  sh(
    `gh release create ${tag} --repo ${REPO} --title "Haxys Flow (Tauri) ${versao}" ` +
      `--notes ${JSON.stringify(notas)} ${paraSubir.map((a) => JSON.stringify(a)).join(" ")}`,
    { stdio: "inherit" },
  );

  console.log(`\nPronto. Conferir o que cada app instalado enxerga:`);
  for (const [edicao, arquivo] of Object.entries(CANAIS)) {
    console.log(
      `  ${edicao}: curl -sL https://github.com/${REPO}/releases/latest/download/${arquivo}`,
    );
  }
}

main();
