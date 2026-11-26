//! AS DUAS EDIÇÕES DO MESMO APLICATIVO — porte de `desktop-app/src/main/edicao.js`.
//!
//! `publica` é a que vai para as agências: Flow, Gemini e Google Flow.
//! `interna` é a de uso próprio: as mesmas três MAIS Haxys Hub e Haxys Core.
//!
//! É UM CÓDIGO SÓ, e essa é a exigência de verdade: toda correção precisa valer nas duas sem
//! ninguém ter que lembrar de repetir nada. Por isso a diferença é UM DADO (o catálogo de
//! abas filtrado por esta constante), nunca um arquivo separado.
//!
//! ── O PADRÃO É `publica`, E A DIREÇÃO IMPORTA ──
//! Quem esquecer a marcação erra para o lado seguro: a edição interna nasce sem Hub e Core
//! (some uma aba de quem sabe onde procurar) em vez de a pública nascer COM eles (as
//! ferramentas internas apareceriam na máquina do cliente).
//!
//! ── DIFERENÇA PARA O ELECTRON ──
//! Lá a edição do pacote vem do `haxysEdicao` que o electron-builder grava no package.json.
//! Aqui não existe esse degrau: `HAXYS_EDICAO` é lida em tempo de COMPILAÇÃO (`option_env!`),
//! então cada binário já nasce sabendo qual é. A variável de ambiente em tempo de execução
//! continua valendo só fora do pacote, para `npm run dev:interna`.

pub const PUBLICA: &str = "publica";
pub const INTERNA: &str = "interna";

/// Gravada no binário pelo build (`HAXYS_EDICAO=interna cargo build`). `None` = pública.
const DO_BUILD: Option<&str> = option_env!("HAXYS_EDICAO");

pub fn edicao() -> &'static str {
    // Em debug a variável de ambiente ainda manda, que é o equivalente ao `start:interna`.
    // No pacote (release) só vale o que foi gravado na compilação — senão qualquer um
    // ligaria as abas internas exportando uma variável antes de abrir o app.
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("HAXYS_EDICAO") {
        return if v == INTERNA { INTERNA } else { PUBLICA };
    }

    match DO_BUILD {
        Some(v) if v == INTERNA => INTERNA,
        _ => PUBLICA,
    }
}

pub fn eh_interna() -> bool {
    edicao() == INTERNA
}
