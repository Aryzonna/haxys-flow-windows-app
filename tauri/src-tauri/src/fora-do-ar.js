// A TELA DE "VOLTANDO JÁ" — o que a aba mostra quando o servidor do Haxys não responde.
//
// Durante um deploy o Coolify troca o contêiner, e por alguns segundos o proxy (Traefik)
// responde 502 com a palavra "Bad Gateway" em texto puro — a pessoa via uma tela preta com
// letra de terminal e não sabia se o app tinha quebrado. Aqui a aba troca essa resposta por
// uma tela com a cara do Flow, explica o que é, e recarrega SOZINHA quando o servidor voltar.
//
// Só nos endereços do Haxys: a tela fala em nome do Haxys, e numa aba do Gemini isso mentiria.
//
// Placeholders trocados pelo Rust: __LOGO__ (data URL do ícone do app).

(function () {
  'use strict';

  if (window.top !== window) return;
  if (location.protocol !== 'https:' || !/(^|\.)haxys\.com\.br$/.test(location.hostname)) return;

  var CODIGOS = { 502: 1, 503: 1, 504: 1 };
  // O que o proxy escreve quando não há a quem repassar. Só vale com o texto CURTO: uma página
  // de verdade que cite "service unavailable" no meio não pode ser trocada.
  var TEXTO_DO_PROXY = /^(bad gateway|service unavailable|gateway time-?out|no available server)\b/i;
  var INTERVALO_MS = 5000;

  function statusDaCarga() {
    try {
      var nav = performance.getEntriesByType('navigation')[0];
      return (nav && nav.responseStatus) || 0;
    } catch (e) {
      return 0;
    }
  }

  function nomeDoServico() {
    var h = location.hostname;
    if (h.indexOf('hub.') === 0) return 'Haxys Hub';
    if (h.indexOf('core.') === 0) return 'Haxys Core';
    return 'Haxys Flow';
  }

  function servidorFora() {
    var status = statusDaCarga();
    if (status) return !!CODIGOS[status];
    // Sem o código (motor antigo), o texto do proxy é o sinal.
    var texto = ((document.body && document.body.innerText) || '').trim();
    return texto.length > 0 && texto.length < 120 && TEXTO_DO_PROXY.test(texto);
  }

  function mostrar() {
    var nome = nomeDoServico();
    var codigo = statusDaCarga();
    document.title = nome;
    document.documentElement.innerHTML =
      '<head><meta charset="utf-8"><title>' + nome + '</title><style>' +
      ':root{color-scheme:dark}' +
      '*{box-sizing:border-box}' +
      'html,body{margin:0;height:100%;background:#070808;color:#e4e4e7;' +
      'font-family:"Segoe UI Variable","Segoe UI",system-ui,sans-serif}' +
      'body{display:flex;align-items:center;justify-content:center;padding:32px}' +
      '.cx{max-width:440px;text-align:center}' +
      '.logo{width:64px;height:64px;border-radius:16px;margin-bottom:28px}' +
      'h1{font-size:22px;font-weight:600;margin:0 0 12px;color:#fafafa}' +
      'p{font-size:14px;line-height:1.6;margin:0 0 10px;color:#a1a1aa}' +
      '.vivo{display:inline-flex;align-items:center;gap:8px;margin:18px 0 26px;font-size:13px;color:#71717a}' +
      '.ponto{width:8px;height:8px;border-radius:50%;background:#20E5EE;animation:p 1.4s ease-in-out infinite}' +
      '@keyframes p{0%,100%{opacity:.25}50%{opacity:1}}' +
      'button{font:inherit;font-size:14px;font-weight:600;padding:10px 22px;border-radius:10px;border:0;' +
      'background:#20E5EE;color:#041314;cursor:pointer}' +
      'button:hover{background:#5eeef4}' +
      'button:disabled{opacity:.6;cursor:default}' +
      '.miudo{margin-top:28px;font-size:12px;color:#52525b}' +
      '</style></head><body><div class="cx">' +
      '<img class="logo" alt="" src="__LOGO__">' +
      '<h1>O ' + nome + ' está voltando</h1>' +
      '<p>O servidor não respondeu agora. Quase sempre é porque acabamos de publicar uma ' +
      'atualização e ele está reiniciando, o que leva menos de um minuto.</p>' +
      '<p>Nada do que você fez se perdeu.</p>' +
      '<div class="vivo"><span class="ponto"></span><span id="estado">A página volta sozinha assim que ele responder.</span></div>' +
      '<div><button id="tentar">Tentar de novo</button></div>' +
      '<p class="miudo">Se passar de 5 minutos, pode ser uma instabilidade: avise a equipe.' +
      (codigo ? ' (código ' + codigo + ')' : '') + '</p>' +
      '</div></body>';

    var botao = document.getElementById('tentar');
    var estado = document.getElementById('estado');
    var inicio = Date.now();

    botao.addEventListener('click', function () {
      botao.disabled = true;
      botao.textContent = 'Tentando…';
      location.reload();
    });

    // Pergunta ao servidor em segundo plano e só recarrega quando ele responder de verdade:
    // recarregar às cegas faria a tela piscar a cada tentativa.
    function sondar() {
      fetch(location.href, { cache: 'no-store', credentials: 'include', redirect: 'manual' })
        .then(function (r) {
          // `opaqueredirect` (status 0) também é resposta do app: o login redirecionando.
          if (r.type === 'opaqueredirect' || r.status < 500) {
            estado.textContent = 'Voltou! Carregando…';
            location.reload();
            return;
          }
          agendar();
        })
        .catch(agendar);
    }
    function agendar() {
      var minutos = Math.floor((Date.now() - inicio) / 60000);
      if (minutos >= 1) {
        estado.textContent = 'Ainda tentando (' + minutos + ' min). A página volta sozinha.';
      }
      setTimeout(sondar, INTERVALO_MS);
    }
    setTimeout(sondar, INTERVALO_MS);
  }

  function conferir() {
    if (servidorFora()) mostrar();
  }

  if (document.readyState === 'loading') {
    document.addEventListener('DOMContentLoaded', conferir, { once: true });
  } else {
    conferir();
  }
})();
