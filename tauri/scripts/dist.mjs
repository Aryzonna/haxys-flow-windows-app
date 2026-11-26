#!/usr/bin/env node
/**
 * CONSTRÓI AS DUAS EDIÇÕES — e existe por causa de uma colisão que passaria despercebida.
 *
 * As duas usam o mesmo `productName` e a mesma versão de propósito (instalar uma por cima da
 * outra tem que ser uma atualização, não uma segunda instalação). Só que isso faz o NSIS
 * escrever os dois instaladores no mesmo caminho, com o mesmo nome — o segundo build apaga o
 * primeiro, e `dist/` acaba com um arquivo só, que parece completo.
 *
 * Por isso cada edição é movida para a sua pasta logo depois de sair do forno.
 */

import { execSync } from "node:child_process";
import { cpSync, mkdirSync, readdirSync, readFileSync, rmSync, existsSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const raiz = join(dirname(fileURLToPath(import.meta.url)), "..");
const bundle = join(raiz, "src-tauri", "target", "release", "bundle");
const saida = join(raiz, "dist-instaladores");

const EDICOES = [
  { nome: "publica", env: {}, config: [] },
  {
    nome: "interna",
    env: { HAXYS_EDICAO: "interna" },
    config: ["--config", "src-tauri/tauri.interna.conf.json"],
  },
];

function construir(edicao) {
  console.log(`\n=== edição ${edicao.nome} ===`);
  execSync(["npx", "tauri", "build", ...edicao.config].join(" "), {
    cwd: raiz,
    stdio: "inherit",
    env: { ...process.env, ...edicao.env },
  });

  const destino = join(saida, edicao.nome);
  rmSync(destino, { recursive: true, force: true });
  mkdirSync(destino, { recursive: true });

  // Três artefatos por edição: o instalador, o pacote de atualização (.zip) e a assinatura
  // (.sig). Sem o .sig o app instalado RECUSA a atualização — o Tauri só instala o que a
  // chave pública embutida validar.
  const nsis = join(bundle, "nsis");
  if (!existsSync(nsis)) {
    throw new Error(`o build da edição ${edicao.nome} não gerou ${nsis}`);
  }

  const arquivos = readdirSync(nsis);
  for (const arquivo of arquivos) {
    cpSync(join(nsis, arquivo), join(destino, arquivo));
  }

  const exigidos = [/\.exe$/, /\.nsis\.zip$/, /\.nsis\.zip\.sig$/];
  const faltando = exigidos.filter((re) => !arquivos.some((a) => re.test(a)));
  if (faltando.length) {
    throw new Error(
      `edição ${edicao.nome} saiu incompleta — faltou ${faltando.join(", ")}. ` +
        `Sem o .sig o app não atualiza; confira TAURI_SIGNING_PRIVATE_KEY.`,
    );
  }

  console.log(`  → ${destino} (${arquivos.length} arquivos)`);
  return { edicao: edicao.nome, arquivos, destino };
}

function main() {
  if (!process.env.TAURI_SIGNING_PRIVATE_KEY && !process.env.TAURI_SIGNING_PRIVATE_KEY_PATH) {
    console.error(
      "Falta a chave de assinatura.\n" +
        "  set TAURI_SIGNING_PRIVATE_KEY_PATH=%USERPROFILE%\\.haxys\\tauri-updater.key\n" +
        "Sem ela o build sai sem .sig e NENHUM app instalado consegue atualizar.",
    );
    process.exit(1);
  }

  const versao = JSON.parse(
    readFileSync(join(raiz, "src-tauri", "tauri.conf.json"), "utf8"),
  ).version;
  console.log(`Haxys Flow (Tauri) ${versao} — construindo as duas edições`);

  const resultados = EDICOES.map(construir);

  console.log("\nPronto:");
  for (const r of resultados) {
    console.log(`  ${r.edicao}: ${r.arquivos.length} arquivos em ${r.destino}`);
  }
  console.log("\nPróximo passo: npm run release");
}

main();
