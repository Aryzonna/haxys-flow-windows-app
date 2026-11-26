import { invoke } from "@tauri-apps/api/core";
import logo from "./assets/logo.png";

/**
 * A BARRA DE TÍTULO — a webview `chrome`, que substitui a title bar que o app Electron
 * injetava com `executeJavaScript` no shell `about:blank`.
 *
 * Nada aqui é catálogo: as abas, a ordem, o nome de cada uma e qual está ativa vêm do Rust
 * (`app_estado_inicial`). O Rust manda redesenhar (`__haxysRedesenhar`) sempre que algo muda
 * por fora desta webview — aba aberta por link, nome trocado pela tela, tecla de aba.
 */

type AbaDaBarra = { id: string; titulo: string; flow: boolean; fechavel: boolean };

let barra: AbaDaBarra[] = [];
let ativa = "haxys";

const $ = (id: string) => document.getElementById(id);

function trocar(id: string) {
  if (id === ativa) return;
  ativa = id;
  desenharAbas();
  invoke("aba_trocar", { nome: id }).catch((e) => console.error("aba_trocar:", e));
}

function desenharAbas() {
  const faixa = $("tabs");
  if (!faixa) return;
  faixa.innerHTML = "";

  for (const aba of barra) {
    const btn = document.createElement("div");
    btn.className = aba.id === ativa ? "tab active" : "tab";
    btn.title = aba.titulo;
    btn.setAttribute("role", "tab");

    const nome = document.createElement("span");
    nome.className = "nome";
    nome.textContent = aba.titulo;
    btn.appendChild(nome);

    if (aba.fechavel) {
      const x = document.createElement("button");
      x.className = "fechar";
      x.title = "Fechar aba (Ctrl+W)";
      x.setAttribute("aria-label", "Fechar aba");
      x.textContent = "×";
      x.addEventListener("click", (e) => {
        e.stopPropagation();
        void invoke("aba_fechar", { id: aba.id });
      });
      btn.appendChild(x);
    }

    btn.addEventListener("click", () => trocar(aba.id));
    // Rodinha fecha, como num navegador.
    btn.addEventListener("auxclick", (e) => {
      if (e.button === 1 && aba.fechavel) void invoke("aba_fechar", { id: aba.id });
    });
    btn.addEventListener("mousedown", (e) => {
      if (e.button === 1) e.preventDefault();
    });
    faixa.appendChild(btn);

    // O "+" mora logo depois da última aba do Flow: é só delas que ele abre mais uma.
    const proxima = barra[barra.indexOf(aba) + 1];
    if (aba.flow && (!proxima || !proxima.flow)) {
      const mais = document.createElement("button");
      mais.className = "nova";
      mais.title = "Nova aba do Flow (Ctrl+T)";
      mais.setAttribute("aria-label", "Nova aba do Flow");
      mais.textContent = "+";
      mais.addEventListener("click", () => void invoke("aba_tecla", { acao: "nova" }));
      faixa.appendChild(mais);
    }
  }
}

async function carregar() {
  try {
    const estado = await invoke<{ barra: AbaDaBarra[]; ativa: string }>("app_estado_inicial");
    barra = estado.barra;
    ativa = estado.ativa;
    desenharAbas();
  } catch (e) {
    console.error("não consegui ler o estado inicial:", e);
  }
}

function ligarControles() {
  const icone = $("logo") as HTMLImageElement | null;
  if (icone) icone.src = logo;

  $("min")?.addEventListener("click", () => void invoke("janela_minimizar"));
  $("max")?.addEventListener("click", () => void invoke("janela_alternar_maximizada"));
  // Fecha PELA REGRA do ajuste (bandeja ou sair), igual ao X do sistema.
  $("close")?.addEventListener("click", () => void invoke("janela_fechar"));

  // O reload acontece na ABA, não aqui: recarregar esta webview apagaria a barra.
  $("recarregar")?.addEventListener("click", () => void invoke("aba_recarregar", { semCache: false }));

  $("atualizar")?.addEventListener("click", () => {
    void invoke("app_atualizacao_instalar");
  });

  // Com o foco na barra, as mesmas teclas das abas.
  window.addEventListener("keydown", (e) => {
    const tecla = e.key.toLowerCase();
    if (e.key === "F5" || (e.ctrlKey && tecla === "r")) {
      e.preventDefault();
      void invoke("aba_recarregar", { semCache: e.shiftKey });
    } else if (e.ctrlKey && tecla === "tab") {
      e.preventDefault();
      void invoke("aba_tecla", { acao: e.shiftKey ? "anterior" : "proxima" });
    } else if (e.ctrlKey && !e.shiftKey && tecla === "t") {
      e.preventDefault();
      void invoke("aba_tecla", { acao: "nova" });
    } else if (e.ctrlKey && !e.shiftKey && tecla === "w") {
      e.preventDefault();
      void invoke("aba_tecla", { acao: "fechar" });
    }
  });
}

declare global {
  interface Window {
    __haxysRedesenhar?: () => void;
    __haxysAtualizacaoPronta?: () => void;
  }
}

window.__haxysRedesenhar = () => void carregar();
window.__haxysAtualizacaoPronta = () => {
  const btn = $("atualizar");
  if (btn) btn.style.display = "flex";
};

ligarControles();
void carregar();
