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
import { homedir } from "node:os";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";

const raiz = join(dirname(fileURLToPath(import.meta.url)), "..");
const bundle = join(raiz, "src-tauri", "target", "release", "bundle");
const saida = join(raiz, "dist-instaladores");

/**
 * A EDIÇÃO INTERNA é `tauri.interna.conf.json` sobreposto ao `tauri.conf.json`, e só o CANAL de
 * atualização muda nela. `identifier` e `productName` ficam iguais de propósito: é o mesmo
 * aplicativo, e instalar uma por cima da outra tem que ser atualização, não segunda instalação.
 *
 * As abas a mais (Hub e Core) NÃO vêm do arquivo — vêm de `HAXYS_EDICAO=interna` na compilação,
 * lido com `option_env!` (edicao.rs): o catálogo precisa estar decidido antes da primeira janela.
 *
 * O arquivo não aceita chave de comentário (`"//"`): o Tauri valida pelo esquema e recusa
 * propriedade desconhecida — por isso a explicação mora aqui. Medido em 01/12/2026: com o
 * comentário, a edição interna não compilava.
 */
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
  // A pasta do NSIS acumula instaladores de builds anteriores (o nome leva a versão). Sem
  // limpar, a cópia abaixo levaria o da versão velha junto, e o release poderia subir o errado.
  rmSync(join(bundle, "nsis"), { recursive: true, force: true });
  execSync(["npx", "tauri", "build", ...edicao.config].join(" "), {
    cwd: raiz,
    stdio: "inherit",
    env: { ...process.env, ...edicao.env },
  });

  const destino = join(saida, edicao.nome);
  rmSync(destino, { recursive: true, force: true });
  mkdirSync(destino, { recursive: true });

  // Dois artefatos por edição: o instalador e a assinatura dele (.sig). No Tauri 2 o próprio
  // instalador é o pacote de atualização — o .nsis.zip era do Tauri 1 e só sai com
  // `createUpdaterArtifacts: "v1Compatible"`. Sem o .sig o app instalado RECUSA a
  // atualização — o Tauri só instala o que a chave pública embutida validar.
  const nsis = join(bundle, "nsis");
  if (!existsSync(nsis)) {
    throw new Error(`o build da edição ${edicao.nome} não gerou ${nsis}`);
  }

  const arquivos = readdirSync(nsis);
  for (const arquivo of arquivos) {
    cpSync(join(nsis, arquivo), join(destino, arquivo));
  }

  const exigidos = [/-setup\.exe$/, /-setup\.exe\.sig$/];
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
  // O Tauri 2 lê a chave de TAURI_SIGNING_PRIVATE_KEY (caminho ou conteúdo). Sem a variável,
  // usamos o lugar combinado. A chave atual não tem senha, mas a variável da senha precisa
  // existir (vazia), senão o assinador para pedindo a senha.
  const chavePadrao = join(homedir(), ".haxys", "tauri-updater.key");
  if (!process.env.TAURI_SIGNING_PRIVATE_KEY && existsSync(chavePadrao)) {
    process.env.TAURI_SIGNING_PRIVATE_KEY = chavePadrao;
  }
  process.env.TAURI_SIGNING_PRIVATE_KEY_PASSWORD ??= "";
  if (!process.env.TAURI_SIGNING_PRIVATE_KEY) {
    console.error(
      `Falta a chave de assinatura em ${chavePadrao}.\n` +
        "Sem ela o build sai sem .sig e NENHUM app instalado consegue atualizar.",
    );
    process.exit(1);
  }

  const versao = JSON.parse(
    readFileSync(join(raiz, "src-tauri", "tauri.conf.json"), "utf8"),
  ).version;
  console.log(`Haxys Flow (app Tauri) ${versao} — construindo as duas edições`);

  const resultados = EDICOES.map(construir);

  console.log("\nPronto:");
  for (const r of resultados) {
    console.log(`  ${r.edicao}: ${r.arquivos.length} arquivos em ${r.destino}`);
  }
  console.log("\nPróximo passo: npm run release");
}

main();
