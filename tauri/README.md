# Haxys Flow para Windows — edição Tauri 2

Porte do app Electron (a raiz deste repositório) para Tauri 2. Os dois **coexistem**:
identificador diferente (`com.haxys.tauri` × `com.haxys.flow`), pasta de dados diferente e canal
de atualização diferente. Instalar um não mexe no outro.

A tela do Flow não sabe qual dos dois está do outro lado: a ponte (`src-tauri/src/ponte.js`)
reproduz o `window.haxys` do preload do Electron, com os mesmos nomes e formatos.

## Rodar

```
npm install
npm run app            # edição pública
npm run app:interna    # com Hub e Core
```

Inspecionar as páginas (inclusive a janela escondida do Jarvis): defina
`WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS=--remote-debugging-port=9333` antes de abrir e use
`http://127.0.0.1:9333/json/list`.

Testes das regras das abas: `cargo test --lib` dentro de `src-tauri/`.

## Publicar

`npm run dist` constrói as duas edições; `npm run release -- --notas <arquivo.md>` publica.

A versão sai como **pré-release** e os manifestos (`latest-tauri.json`, `interna-tauri.json`)
moram na release fixa `tauri-canal`. Nunca publique uma versão do Tauri como release normal:
ela viraria a "mais recente" do repositório e os apps Electron instalados parariam de atualizar.

O atualizador exige assinatura: a chave privada fica em `%USERPROFILE%\.haxys\tauri-updater.key`.
Perder a chave = nenhum app instalado volta a atualizar.

## Onde mora cada coisa (`src-tauri/src/`)

| Arquivo | O que faz |
|---|---|
| `abas.rs` / `abas_do_flow.rs` | Abas (várias do Flow, uma por serviço); as regras têm testes |
| `ponte.rs` / `ponte.js` | Comandos que a tela chama e o script injetado em cada página |
| `atalhos.rs` | Atalho do widget e atalhos globais do Copiloto (compartilhados entre abas) |
| `jarvis.rs` | Janela escondida com a escuta do Jarvis, que volta sozinha quando cai |
| `webview2.rs` | O que o Tauri não expõe: microfone sem diálogo, recarregar sem cache, limpar cache |
| `login.rs` | Popup de login da Google com user agent de celular |
| `capabilities/` | Quem pode chamar o quê — a cerca de segurança é dado, não código |

Regra que custou caro: reação a evento do motor (título, carga, janela nova) passa por
`crate::depois`, e comando que mexe em janela é `async`. Mexer em webview dentro do evento trava
o app inteiro.
