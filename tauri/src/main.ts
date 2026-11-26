import { invoke } from "@tauri-apps/api/core";

/**
 * A BARRA DE TÍTULO — a webview `chrome`, que substitui a title bar que o app Electron
 * injetava com `executeJavaScript` no shell `about:blank`.
 *
 * Nada aqui é catálogo: as abas, quais estão ligadas e qual está ativa vêm do Rust
 * (`app_estado_inicial`), que lê do mesmo `settings` que a bandeja e a tela do Flow usam. Uma
 * segunda lista aqui envelheceria sozinha na primeira aba nova.
 */

type Aba = { nome: string; titulo: string; fixa: boolean };

let abas: Aba[] = [];
let visiveis: string[] = [];
let ativa = "haxys";

const $ = (id: string) => document.getElementById(id);

function desenharAbas() {
  const barra = $("tabs");
  if (!barra) return;
  barra.innerHTML = "";

  for (const aba of abas) {
    if (!visiveis.includes(aba.nome)) continue;

    const btn = document.createElement("button");
    btn.textContent = aba.titulo;
    btn.className = aba.nome === ativa ? "tab active" : "tab";
    btn.addEventListener("click", () => {
      if (aba.nome === ativa) return;
      ativa = aba.nome;
      desenharAbas();
      invoke("aba_trocar", { nome: aba.nome }).catch((e) => console.error("aba_trocar:", e));
    });
    barra.appendChild(btn);
  }
}

async function carregar() {
  try {
    const estado = await invoke<{
      abas: Aba[];
      visiveis: string[];
      ativa: string;
    }>("app_estado_inicial");
    abas = estado.abas;
    visiveis = estado.visiveis;
    ativa = estado.ativa;
    desenharAbas();
  } catch (e) {
    console.error("não consegui ler o estado inicial:", e);
  }
}

function ligarControles() {
  $("min")?.addEventListener("click", () => void invoke("janela_minimizar"));
  $("max")?.addEventListener("click", () => void invoke("janela_alternar_maximizada"));
  // Fecha PELA REGRA do ajuste (bandeja ou sair), igual ao X do sistema — por isso passa pelo
  // Rust em vez de chamar o `close()` da janela direto.
  $("close")?.addEventListener("click", () => void invoke("janela_fechar"));

  $("recarregar")?.addEventListener("click", () => {
    // O reload precisa acontecer na ABA, não aqui: recarregar esta webview apagaria a barra.
    void invoke("aba_trocar", { nome: ativa });
    void invoke("app_estado_inicial").then(() => window.dispatchEvent(new Event("haxys:recarregar")));
  });

  $("atualizar")?.addEventListener("click", () => {
    void invoke("app_atualizacao_instalar");
  });
}

/**
 * Chamados pelo Rust via `eval` quando algo muda por fora desta webview — a tela de ajustes do
 * Flow desligando uma aba, ou o atualizador terminando um download. São duas webviews irmãs
 * que não se enxergam; o Rust é o único caminho entre elas.
 */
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
