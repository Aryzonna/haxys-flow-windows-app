// A PONTE INJETADA EM TODA WEBVIEW — porte de `desktop-app/src/preload/preload.js`.
//
// No Electron isto é um preload rodando em contexto Node com `contextBridge`. Aqui é um
// `initialization_script` do Tauri: roda no mundo da própria página, antes de qualquer script
// dela. Não existe contexto isolado — então NÃO há `contextBridge`, e o que definimos fica
// alcançável pela página. Para as cinco abas isso é aceitável pelo mesmo motivo que já valia
// no Electron: a cerca de verdade não é o isolamento, é QUEM PODE CHAMAR o outro lado.
//
// E essa cerca aqui é do runtime, não nossa: a capability `flow-ponte` declara
// `remote.urls = ["https://flow2.haxys.com.br/*"]`, e o Tauri recusa `invoke` de qualquer
// outra origem antes do comando existir. É o `ehPedidoDoFlow` do Electron virado dado.
//
// Placeholders trocados pelo Rust: __CHROME_VERSION__, __ORIGEM_DO_FLOW__.

(function () {
  'use strict';

  var CV = '__CHROME_VERSION__';
  var CMJ = CV.split('.')[0];
  var ORIGEM_DO_FLOW = '__ORIGEM_DO_FLOW__';

  // ── 1. Disfarce de navegador ───────────────────────────────────────
  //
  // A tela de login da Google recusa Chromium embarcado. O app Electron precisa apagar a
  // marca "Electron" de `navigator.userAgentData.brands` e INVENTAR `window.chrome`, que lá
  // não existe.
  //
  // Aqui o ponto de partida é outro: o WebView2 É Chromium, e `window.chrome` já existe de
  // verdade (com `chrome.webview`, que é por onde o Tauri conversa — apagá-lo quebraria o
  // `invoke`). Então só reescrevemos as marcas, que é onde aparece o nome do embarcador.
  try {
    if (window.location.protocol.indexOf('http') === 0) {
      var brands = Object.freeze([
        Object.freeze({ brand: 'Google Chrome', version: CMJ }),
        Object.freeze({ brand: 'Chromium', version: CMJ }),
        Object.freeze({ brand: 'Not?A_Brand', version: '99' })
      ]);
      var fullVersionList = Object.freeze([
        Object.freeze({ brand: 'Google Chrome', version: CV }),
        Object.freeze({ brand: 'Chromium', version: CV }),
        Object.freeze({ brand: 'Not?A_Brand', version: '99.0.0.0' })
      ]);
      Object.defineProperty(navigator, 'userAgentData', {
        value: Object.freeze({
          brands: brands,
          mobile: false,
          platform: 'Windows',
          getHighEntropyValues: function () {
            return Promise.resolve({
              brands: brands, fullVersionList: fullVersionList, mobile: false,
              platform: 'Windows', platformVersion: '15.0.0',
              architecture: 'x86', bitness: '64',
              model: '', uaFullVersion: CV, wow64: false
            });
          },
          toJSON: function () { return { brands: brands, mobile: false, platform: 'Windows' }; }
        }),
        configurable: false, enumerable: true
      });
    }
  } catch (e) {}

  try {
    Object.defineProperty(navigator, 'webdriver', {
      get: function () { return false; },
      configurable: true
    });
  } catch (e) {}

  // Passkeys desligadas: sem isto o Windows abre o diálogo nativo de segurança no meio do
  // login, e dentro de uma janela sem decoração ele fica órfão na tela.
  try {
    if (navigator.credentials) {
      var getOriginal = navigator.credentials.get;
      navigator.credentials.get = function (options) {
        if (options && options.publicKey) {
          return Promise.reject(new DOMException('Passkeys are disabled in this environment', 'NotAllowedError'));
        }
        return getOriginal.apply(this, arguments);
      };
      var createOriginal = navigator.credentials.create;
      navigator.credentials.create = function (options) {
        if (options && options.publicKey) {
          return Promise.reject(new DOMException('Passkeys are disabled in this environment', 'NotAllowedError'));
        }
        return createOriginal.apply(this, arguments);
      };
    }
  } catch (e) {}

  // ── 2. A ponte ─────────────────────────────────────────────────────

  function invoke(comando, args) {
    var internals = window.__TAURI_INTERNALS__;
    if (!internals || typeof internals.invoke !== 'function') {
      return Promise.reject(new Error('IPC indisponível nesta origem'));
    }
    return internals.invoke(comando, args || {});
  }

  var ouvintesDoAtalho = [];

  var ponte = {
    minimize: function () { invoke('janela_minimizar').catch(function () {}); },
    close: function () { invoke('janela_fechar').catch(function () {}); },
    switchTab: function (nome) { invoke('aba_trocar', { nome: nome }).catch(function () {}); }
  };

  // A TELA DESCOBRE O QUE ESTE APP SABE FAZER PELA PRESENÇA DA FUNÇÃO, nunca pela versão.
  //
  // O Flow é carregado da web: a tela nova chega a todo mundo no deploy, mas o app só muda
  // quando o atualizador terminar e a pessoa reiniciar. Nessa janela, uma tela nova conversa
  // com um app VELHO. Checar versão exigiria uma tabela de "o que existe em cada versão" que
  // ninguém mantém; checar a função é sempre verdade. (`suporta()` em lib/desktop/bridge.ts.)
  //
  // Espelha a lista do preload.js — mesmos nomes, mesma forma de retorno.
  if (window.location.origin === ORIGEM_DO_FLOW) {
    ponte.app = {
      versao: function () { return invoke('app_versao'); },
      catalogoDeAbas: function () { return invoke('app_abas'); },
      lerAjustes: function () { return invoke('app_ajustes_ler'); },
      gravarAjuste: function (chave, valor) {
        return invoke('app_ajustes_gravar', { chave: chave, valor: valor });
      },
      procurarAtualizacao: function () { return invoke('app_atualizacao_procurar'); },
      instalarAtualizacao: function () { return invoke('app_atualizacao_instalar'); },
      limparCache: function () { return invoke('app_manutencao_limpar_cache'); },
      sairDasContas: function () { return invoke('app_manutencao_sair_das_contas'); },
      abrirPastaDeDados: function () { return invoke('app_manutencao_abrir_pasta'); },
      abrirLog: function () { return invoke('app_manutencao_abrir_log'); },
      limparLog: function () { return invoke('app_manutencao_limpar_log'); },
      reiniciar: function () { return invoke('app_reiniciar'); },
      /** A escuta do Jarvis está viva na janela escondida? Com `true`, a aba não pega o microfone. */
      jarvisEscondido: function () { return invoke('app_jarvis_escondido'); },

      /**
       * Os atalhos do copiloto de voz, registrados no sistema inteiro em nome desta página.
       * A página manda as combinações porque é lá que elas são escolhidas; aqui é só o registrador.
       */
      registrarAtalhosGlobais: function (combinacoes) {
        return invoke('app_copiloto_atalhos', { combinacoes: Array.isArray(combinacoes) ? combinacoes : [] });
      },

      /** O disparo de volta. Devolve a função que cancela a inscrição. */
      aoDispararAtalhoGlobal: function (ouvinte) {
        if (typeof ouvinte !== 'function') return function () {};
        ouvintesDoAtalho.push(ouvinte);
        return function () {
          var i = ouvintesDoAtalho.indexOf(ouvinte);
          if (i >= 0) ouvintesDoAtalho.splice(i, 1);
        };
      },

      motorEstado: function () { return invoke('motor_estado'); },
      motorParear: function (a) {
        var dados = a || {};
        return invoke('motor_parear', {
          token: dados.token,
          computadorId: dados.computadorId,
          url: dados.url
        });
      },
      motorDesparear: function () { return invoke('motor_desparear'); }
    };

    // O Rust chama isto (por `eval`) quando a tecla global dispara nesta página.
    Object.defineProperty(window, '__haxysAtalhoGlobal', {
      value: function (combinacao) {
        ouvintesDoAtalho.slice().forEach(function (o) {
          try { o(String(combinacao)); } catch (e) { console.error(e); }
        });
      },
      configurable: false, writable: false, enumerable: false
    });

    // RODINHA E CTRL+CLIQUE NUM LINK DO FLOW ABREM ABA ATRÁS, como num navegador. O WebView2 avisa
    // "janela nova" sem dizer qual foi o clique, então a ponte pega esses dois antes do motor.
    // Shift+clique vai para a frente. Link de outro site segue o caminho normal.
    var linkDoFlow = function (e) {
      var alvo = e.target && e.target.closest ? e.target.closest('a[href]') : null;
      if (!alvo) return null;
      try {
        var u = new URL(alvo.href, window.location.href);
        return u.origin === ORIGEM_DO_FLOW ? u.toString() : null;
      } catch (err) { return null; }
    };
    window.addEventListener('click', function (e) {
      if (e.button !== 0 || !(e.ctrlKey || e.metaKey || e.shiftKey)) return;
      var url = linkDoFlow(e);
      if (!url) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      invoke('aba_abrir', { url: url, naFrente: e.shiftKey && !e.ctrlKey }).catch(function () {});
    }, true);
    window.addEventListener('auxclick', function (e) {
      if (e.button !== 1) return;
      var url = linkDoFlow(e);
      if (!url) return;
      e.preventDefault();
      e.stopImmediatePropagation();
      invoke('aba_abrir', { url: url, naFrente: false }).catch(function () {});
    }, true);
    // Sem isto o clique da rodinha liga a rolagem automática antes do `auxclick`.
    window.addEventListener('mousedown', function (e) {
      if (e.button === 1 && linkDoFlow(e)) e.preventDefault();
    }, true);
  }

  window.haxys = ponte;

  // `lib/openExternal` do Flow chama por aqui. O nome continua `electronAPI` de propósito:
  // é o que o código da web já procura, e `ehAppDesktop()` aceita qualquer uma das duas
  // pontes. Renomear exigiria mexer no Flow para ganhar nada.
  window.electronAPI = {
    openExternal: function (url) { return invoke('abrir_externo', { url: url }); }
  };

  // ── 3. Atalhos de teclado ──────────────────────────────────────────
  //
  // Aqui não existe barra de navegador, e o Tauri não instala barra de menu no Windows — sem
  // isto o único caminho para mudar o tamanho da página seria a tela de ajustes, e ninguém
  // procura uma tela de configuração para dar um zoom. O zoom nativo do WebView2 está
  // desligado de propósito: ele mudaria a página por fora do ajuste gravado.
  //
  // As teclas de aba (Ctrl+T, Ctrl+W, Ctrl+Tab) também moram aqui: no Electron eram atalhos do
  // menu, que valem na janela toda; no Tauri a tecla só chega à webview com foco.
  window.addEventListener('keydown', function (e) {
    if (e.key === 'F12' && !e.ctrlKey && !e.altKey) {
      e.preventDefault();
      invoke('aba_devtools').catch(function () {});
      return;
    }
    if (!e.ctrlKey || e.altKey || e.metaKey) {
      if (e.key === 'F5') {
        e.preventDefault();
        invoke('aba_recarregar', { semCache: e.shiftKey }).catch(function () {});
      }
      return;
    }

    var tecla = (e.key || '').toLowerCase();
    if (tecla === 'tab') {
      e.preventDefault();
      invoke('aba_tecla', { acao: e.shiftKey ? 'anterior' : 'proxima' }).catch(function () {});
      return;
    }
    if (tecla === 't' && !e.shiftKey) {
      e.preventDefault();
      invoke('aba_tecla', { acao: 'nova' }).catch(function () {});
      return;
    }
    if (tecla === 'w' && !e.shiftKey) {
      e.preventDefault();
      invoke('aba_tecla', { acao: 'fechar' }).catch(function () {});
      return;
    }
    if (tecla === 'i' && e.shiftKey) {
      e.preventDefault();
      invoke('aba_devtools').catch(function () {});
      return;
    }

    if (e.key === '=' || e.key === '+') {
      e.preventDefault();
      invoke('zoom_ajustar', { passo: 0.1 }).catch(function () {});
    } else if (e.key === '-' || e.key === '_') {
      e.preventDefault();
      invoke('zoom_ajustar', { passo: -0.1 }).catch(function () {});
    } else if (e.key === '0') {
      e.preventDefault();
      invoke('zoom_ajustar', { passo: 0 }).catch(function () {});
    } else if (tecla === 'r') {
      e.preventDefault();
      invoke('aba_recarregar', { semCache: e.shiftKey }).catch(function () {});
    }
  }, true);

  // ── 4. Aparência ───────────────────────────────────────────────────
  // O mesmo CSS que o Electron põe em cada view (VIEW_CSS no main.js).
  window.addEventListener('DOMContentLoaded', function () {
    var style = document.createElement('style');
    style.textContent = [
      '::-webkit-scrollbar { width: 6px !important; height: 6px !important; }',
      '::-webkit-scrollbar-track { background: transparent !important; }',
      '::-webkit-scrollbar-thumb { background: rgba(255,255,255,0.15) !important; border-radius: 3px !important; }',
      '::-webkit-scrollbar-thumb:hover { background: rgba(255,255,255,0.25) !important; }',
      '* { scroll-behavior: smooth !important; }',
      '[data-install-prompt], [aria-label*="install"], [aria-label*="download app"] { display: none !important; }'
    ].join('\n');
    document.head.appendChild(style);
  });
})();
