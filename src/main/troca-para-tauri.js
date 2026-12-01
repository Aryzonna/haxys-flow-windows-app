/**
 * A PONTE PARA O APP NOVO — a última coisa que o app Electron faz.
 *
 * O app foi reescrito em Tauri 2 (pasta `tauri/` deste repositório). Os dois têm identidades
 * diferentes (`com.haxys.flow` × `com.haxys.tauri`), então o atualizador do Electron NÃO
 * consegue instalar o novo por cima: é outra instalação. Esta versão faz a passagem uma vez:
 *
 *   1. Pergunta (Trocar agora / Mais tarde). "Mais tarde" volta a perguntar na próxima abertura.
 *   2. Lê o manifesto do canal do Tauri da MESMA edição (pública × interna) e baixa o instalador.
 *   3. Confere a assinatura com a chave pública do atualizador do Tauri — o instalador vai rodar
 *      como administrador, então ele só roda se a assinatura for nossa.
 *   4. Copia os ajustes (o formato é o mesmo: o Tauri portou as chaves) e desliga o início com o
 *      Windows deste app — o novo religa o dele a partir dos ajustes copiados.
 *   5. Sobe UM script com UMA autorização do Windows que: espera este app fechar, desinstala
 *      este, instala o novo e abre o novo (sem privilégio de administrador). A ordem e o plano B
 *      estão em `escreverScript`. O que aconteceu fica em `%TEMP%\haxys-troca-para-tauri.log`.
 *
 * Os logins NÃO passam: o Electron e o WebView2 guardam cookies em formatos diferentes, e a
 * pessoa entra de novo uma vez. O aviso diz isso antes.
 */

const { app, dialog } = require('electron');
const { spawn } = require('child_process');
const fs = require('fs');
const os = require('os');
const path = require('path');
const { EH_INTERNA } = require('./edicao');
const { assinaturaValida } = require('./assinatura-minisign');
const { desligarInstalacaoAoSair } = require('./updater');

const CANAL = 'https://github.com/Aryzonna/haxys-flow-windows-app/releases/download/tauri-canal';
const MANIFESTO = EH_INTERNA ? 'interna-tauri.json' : 'latest-tauri.json';

/** Pasta de dados do app novo: `%APPDATA%\<identifier>`. */
const IDENTIFICADOR_TAURI = 'com.haxys.tauri';
const ARQUIVO_DE_AJUSTES = 'haxysflow-settings.json';

/** Onde o instalador do Tauri (NSIS, perMachine) põe o app, e o nome do executável. */
const PASTA_TAURI = path.join(process.env.ProgramW6432 || process.env.ProgramFiles || 'C:\\Program Files', 'Haxys Flow');
const EXE_TAURI = 'haxys-flow.exe';

const ESPERA_INICIAL_MS = 15 * 1000;

function log(...partes) {
  console.log('[HaxysFlow] [troca]', ...partes);
}

// ── Passos ───────────────────────────────────────────────────────────────────

async function baixar(url) {
  const resposta = await fetch(url, { redirect: 'follow' });
  if (!resposta.ok) throw new Error(`${url} respondeu ${resposta.status}`);
  return Buffer.from(await resposta.arrayBuffer());
}

async function buscarInstalador() {
  // O GitHub serve o arquivo do canal por cópia temporária por alguns minutos depois de ele ser
  // sobrescrito (medido em 01/12/2026: devolveu a versão anterior). O `?t=` pede uma nova; e se
  // mesmo assim vier a anterior, o app novo se atualiza sozinho na primeira abertura.
  const manifesto = JSON.parse(
    (await baixar(`${CANAL}/${MANIFESTO}?t=${Date.now()}`)).toString('utf8'),
  );
  const alvo = manifesto.platforms && manifesto.platforms['windows-x86_64'];
  if (!alvo || !alvo.url || !alvo.signature) throw new Error('manifesto sem instalador para Windows');

  const conteudo = await baixar(alvo.url);
  if (!assinaturaValida(conteudo, alvo.signature)) {
    throw new Error('a assinatura do instalador não confere — não vou rodar');
  }

  const destino = path.join(os.tmpdir(), `haxys-flow-tauri-${manifesto.version}-setup.exe`);
  fs.writeFileSync(destino, conteudo);
  return { caminho: destino, versao: manifesto.version };
}

/** Só copia se o app novo ainda não tiver ajustes próprios — nunca sobrescreve os dele. */
function copiarAjustes() {
  const origem = path.join(app.getPath('userData'), ARQUIVO_DE_AJUSTES);
  const pasta = path.join(app.getPath('appData'), IDENTIFICADOR_TAURI);
  const destino = path.join(pasta, ARQUIVO_DE_AJUSTES);
  if (!fs.existsSync(origem) || fs.existsSync(destino)) return false;
  fs.mkdirSync(pasta, { recursive: true });
  fs.copyFileSync(origem, destino);
  return true;
}

function textoPs(valor) {
  return `'${String(valor).replace(/'/g, "''")}'`;
}

/**
 * O script que roda como administrador. Ele mesmo decide o que fazer se algo falhar, porque
 * quando ele roda este app já fechou.
 */
function escreverScript(instalador) {
  const desinstalador = path.join(path.dirname(process.execPath), `Uninstall ${app.getName()}.exe`);
  const esteApp = process.execPath;
  const exeNovo = path.join(PASTA_TAURI, EXE_TAURI);
  const registro = path.join(os.tmpdir(), 'haxys-troca-para-tauri.log');

  // ── A ORDEM IMPORTA: DESINSTALAR ANTES DE INSTALAR ──
  // Os dois se chamam "Haxys Flow", então o novo vai para a MESMA pasta do antigo
  // (`Program Files\Haxys Flow`), e o desinstalador do antigo apaga a pasta inteira. Instalar
  // primeiro faria a desinstalação levar o app novo junto.
  //
  // O preço é uma janela em que nenhum dos dois está instalado. Por isso, se a instalação falhar
  // duas vezes, o instalador (já conferido) abre NA TELA, para a pessoa concluir — ela nunca fica
  // sem caminho de volta.
  const script = `
$ErrorActionPreference = 'Continue'
$registro = ${textoPs(registro)}
function Anotar($t) { Add-Content -Path $registro -Encoding UTF8 -Value ("{0:s} {1}" -f (Get-Date), $t) }
Anotar 'começou'
Wait-Process -Id ${process.pid} -Timeout 60 -ErrorAction SilentlyContinue
Start-Sleep -Seconds 2

$antigo = ${textoPs(esteApp)}
if (Test-Path ${textoPs(desinstalador)}) {
  Start-Process -FilePath ${textoPs(desinstalador)} -ArgumentList '/S /allusers' -Wait
  # O desinstalador do electron-builder se copia para outra pasta e segue de lá; o -Wait volta
  # antes do fim. Esperar o executável antigo sumir é o sinal confiável.
  for ($i = 0; $i -lt 90 -and (Test-Path $antigo); $i++) { Start-Sleep -Seconds 2 }
  if (Test-Path $antigo) { Anotar 'o antigo continua no disco depois de 3 min; seguindo' }
  else { Anotar 'antigo desinstalado' }
} else {
  Anotar 'desinstalador do antigo não encontrado'
}

$exeNovo = ${textoPs(exeNovo)}
for ($tentativa = 1; $tentativa -le 2 -and -not (Test-Path $exeNovo); $tentativa++) {
  $p = Start-Process -FilePath ${textoPs(instalador)} -ArgumentList '/S' -Wait -PassThru
  Anotar ("instalação, tentativa " + $tentativa + ": saiu com " + $p.ExitCode)
}

if (-not (Test-Path $exeNovo)) {
  Anotar 'o app novo não apareceu depois de duas tentativas; abrindo o instalador na tela'
  Start-Process -FilePath ${textoPs(instalador)}
  exit 1
}

# explorer.exe abre o app como o usuário da sessão, SEM administrador — um WebView2 elevado não
# aceita arrastar arquivos e grava dados com dono errado.
Start-Process explorer.exe -ArgumentList ('"' + $exeNovo + '"')
Anotar 'app novo aberto'
Remove-Item -Path ${textoPs(instalador)} -ErrorAction SilentlyContinue
`;
  const caminho = path.join(os.tmpdir(), 'haxys-troca-para-tauri.ps1');
  // BOM: o PowerShell 5.1 lê .ps1 sem BOM como ANSI e estragaria os acentos.
  fs.writeFileSync(caminho, '\ufeff' + script, 'utf8');
  return caminho;
}

/** Pede a elevação. Resolve true se a pessoa autorizou (o script está rodando). */
function rodarComoAdministrador(script) {
  return new Promise((resolve) => {
    const argumentos = `-NoProfile -ExecutionPolicy Bypass -WindowStyle Hidden -File "${script}"`;
    const comando =
      `Start-Process powershell.exe -Verb RunAs -WindowStyle Hidden -ArgumentList ${textoPs(argumentos)}`;
    const filho = spawn('powershell.exe', ['-NoProfile', '-Command', comando], {
      windowsHide: true,
    });
    filho.on('error', () => resolve(false));
    filho.on('exit', (codigo) => resolve(codigo === 0));
  });
}

let emAndamento = false;

async function trocar(janela) {
  if (emAndamento) return;
  emAndamento = true;
  try {
    const escolha = await dialog.showMessageBox(janela, {
      type: 'info',
      buttons: ['Trocar agora', 'Mais tarde'],
      defaultId: 0,
      cancelId: 1,
      title: 'Haxys Flow — app novo',
      message: 'O Haxys Flow tem um app novo, mais leve.',
      detail:
        'A troca leva menos de um minuto: o app fecha, o novo é instalado e abre sozinho. ' +
        'Os seus ajustes vão junto, mas você vai precisar entrar de novo (Haxys, Gemini e Google Flow). ' +
        'O Windows vai pedir permissão para instalar.',
    });
    if (escolha.response !== 0) {
      log('adiada para a próxima abertura');
      return;
    }

    log('baixando o app novo…');
    const { caminho, versao } = await buscarInstalador();
    log(`instalador ${versao} baixado e conferido`);

    const script = escreverScript(caminho);
    const autorizado = await rodarComoAdministrador(script);
    if (!autorizado) {
      log('a autorização do Windows foi negada');
      await dialog.showMessageBox(janela, {
        type: 'warning',
        message: 'A troca não aconteceu.',
        detail: 'O Windows não autorizou a instalação. Vamos perguntar de novo na próxima vez que o app abrir.',
      });
      return;
    }

    if (copiarAjustes()) log('ajustes copiados para o app novo');
    // O app novo religa o início com o Windows dele a partir dos ajustes copiados.
    app.setLoginItemSettings({ openAtLogin: false });

    desligarInstalacaoAoSair();
    log('fechando para a troca');
    app.isQuitting = true;
    app.quit();
  } catch (e) {
    log('falhou:', e.message);
  } finally {
    emAndamento = false;
  }
}

/** Chamado no arranque. Só no app instalado: rodando do código, não há o que trocar. */
function agendarTroca(janela) {
  if (!app.isPackaged || process.platform !== 'win32') return;
  setTimeout(() => void trocar(janela), ESPERA_INICIAL_MS);
}

module.exports = { agendarTroca };
