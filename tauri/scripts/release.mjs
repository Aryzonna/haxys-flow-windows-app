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
import {
  readFileSync,
  writeFileSync,
  readdirSync,
  existsSync,
  copyFileSync,
  mkdirSync,
  rmSync,
} from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const raiz = join(dirname(fileURLToPath(import.meta.url)), "..");
const saida = join(raiz, "dist-instaladores");
const REPO = "Aryzonna/haxys-flow-windows-app";
const ALVO = "windows-x86_64";
/** A release fixa onde moram os manifestos (ver o comentário em `main`). Os endpoints em
 *  tauri.conf.json e tauri.interna.conf.json apontam para ela. */
const TAG_DO_CANAL = "tauri-canal";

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
 *
 * E sem espaço nem parêntese: o GitHub troca esses caracteres no nome do arquivo que sobe
 * ("Haxys Flow (Tauri)" vira outra coisa), e a URL que o manifesto anuncia daria 404 — o app
 * instalado acharia a versão nova e falharia ao baixá-la. Por isso o nome é montado aqui, e não
 * herdado do NSIS.
 */
function nomeNaRelease(edicao, arquivo, versao) {
  const prefixo = edicao === "publica" ? "haxys-flow-tauri" : "haxys-flow-tauri-interna";
  const extensao = arquivo.endsWith(".nsis.zip") ? ".nsis.zip" : ".exe";
  return `${prefixo}_${versao}_x64-setup${extensao}`;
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

  // Os arquivos vão para a release com o nome FINAL copiados para uma pasta à parte: o
  // `arquivo#rótulo` do `gh` muda só o rótulo exibido, não o nome do arquivo — as duas edições
  // subiriam com o mesmo nome e a segunda substituiria a primeira.
  const preparo = join(saida, "_subir");
  rmSync(preparo, { recursive: true, force: true });
  mkdirSync(preparo, { recursive: true });

  const instaladores = [];
  const manifestos = [];
  for (const p of pacotes) {
    const assinatura = readFileSync(join(p.pasta, p.sig), "utf8").trim();
    const zipNaRelease = nomeNaRelease(p.edicao, p.zip, versao);
    const exeNaRelease = nomeNaRelease(p.edicao, p.exe, versao);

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

    copyFileSync(join(p.pasta, p.exe), join(preparo, exeNaRelease));
    copyFileSync(join(p.pasta, p.zip), join(preparo, zipNaRelease));
    const caminho = join(preparo, CANAIS[p.edicao]);
    writeFileSync(caminho, JSON.stringify(manifesto, null, 2));

    instaladores.push(join(preparo, exeNaRelease), join(preparo, zipNaRelease));
    manifestos.push(caminho);
  }

  // ── A RELEASE DO TAURI NUNCA PODE SER A "MAIS RECENTE" DO REPOSITÓRIO ──
  // O repositório é o mesmo do app Electron, e o atualizador do Electron procura o `latest.yml`
  // na release mais recente. Uma release do Tauri publicada como normal viraria a mais recente,
  // o Electron não acharia o arquivo dele lá e TODOS os apps Electron instalados parariam de
  // atualizar, em silêncio. Por isso a versão sai como PRÉ-RELEASE, e os manifestos moram numa
  // release fixa (`tauri-canal`, também pré-release) que é sobrescrita a cada publicação.
  console.log(`Publicando ${tag} (pré-release) com ${instaladores.length} arquivos…`);
  // As notas vão por arquivo: passadas na linha de comando, as quebras de linha chegariam ao
  // GitHub como "\n" literal.
  const arquivoDasNotas = join(preparo, "notas.md");
  writeFileSync(arquivoDasNotas, notas.trim());
  sh(
    `gh release create ${tag} --repo ${REPO} --prerelease --title "Haxys Flow (Tauri) ${versao}" ` +
      `--notes-file ${JSON.stringify(arquivoDasNotas)} ${instaladores.map((a) => JSON.stringify(a)).join(" ")}`,
    { stdio: "inherit" },
  );

  let canalExiste = true;
  try {
    sh(`gh release view ${TAG_DO_CANAL} --repo ${REPO}`, { stdio: "pipe" });
  } catch {
    canalExiste = false;
  }
  if (!canalExiste) {
    sh(
      `gh release create ${TAG_DO_CANAL} --repo ${REPO} --prerelease ` +
        `--title "Canal de atualização do app Tauri" ` +
        `--notes "Não apagar: os apps Tauri instalados leem daqui o manifesto da versão nova."`,
      { stdio: "inherit" },
    );
  }
  // Por último, de propósito: o app só enxerga a versão nova quando o instalador já está no ar.
  sh(
    `gh release upload ${TAG_DO_CANAL} --repo ${REPO} --clobber ` +
      manifestos.map((a) => JSON.stringify(a)).join(" "),
    { stdio: "inherit" },
  );

  console.log(`\nPronto. Conferir o que cada app instalado enxerga:`);
  for (const [edicao, arquivo] of Object.entries(CANAIS)) {
    console.log(
      `  ${edicao}: curl -sL https://github.com/${REPO}/releases/download/${TAG_DO_CANAL}/${arquivo}`,
    );
  }
}

main();
