//! AS ABAS DO FLOW — porte de `src/main/abas-do-flow.js` do app Electron.
//!
//! Várias telas do Flow abertas ao mesmo tempo, sem nunca sair do Flow. Os outros serviços
//! (Gemini, Google Flow, Hub, Core) continuam sendo uma aba só.
//!
//! NÃO HÁ CAMPO DE ENDEREÇO, E ISSO É A CERCA: uma aba do Flow nasce pelo "+" (que abre a raiz)
//! ou por um link do PRÓPRIO Flow aberto em aba nova. Quem decide se o link é do Flow é
//! `eh_endereco_do_flow`, pela origem exata — subdomínio vizinho não conta.
//!
//! Este arquivo não fala com o Tauri: são as regras, para o teste provar sem abrir janela.

use tauri::Url;

use crate::navegacao::ORIGEM_DO_FLOW;
use crate::settings::ABA_FIXA;

/// O que a trilha do Flow acrescenta ao título da página (`Topbar` no Flow). Trocar exige
/// trocar dos dois lados.
pub const SUFIXO_DA_TRILHA: &str = "· Haxys Flow";
pub const NOME_PADRAO: &str = "Haxys Flow";

/// A primeira aba do Flow é o próprio nome do serviço (`haxys`); as outras, `haxys:N`.
const SEPARADOR: char = ':';

pub fn servico_da_aba(id: &str) -> &str {
    id.split(SEPARADOR).next().unwrap_or(id)
}

pub fn eh_aba_do_flow(id: &str) -> bool {
    servico_da_aba(id) == ABA_FIXA
}

pub fn id_de_aba_do_flow(numero: u32) -> String {
    if numero <= 1 {
        ABA_FIXA.to_string()
    } else {
        format!("{ABA_FIXA}{SEPARADOR}{numero}")
    }
}

pub fn eh_endereco_do_flow(url: &Url) -> bool {
    url.origin().ascii_serialization() == ORIGEM_DO_FLOW
}

/// O nome que a aba mostra, a partir do título da página.
///
/// Com o sufixo da trilha, é a tela ("Tarefas", o nome do cliente…). Sem ele, o título só serve
/// se for de verdade de uma página: o genérico do site e o endereço que o navegador usa como
/// título enquanto carrega diriam menos que o nome do app.
pub fn nome_da_aba(titulo: &str) -> String {
    let titulo = titulo.trim();
    if let Some(resto) = titulo.strip_suffix(SUFIXO_DA_TRILHA) {
        let resto = resto.trim();
        return if resto.is_empty() { NOME_PADRAO.to_string() } else { resto.to_string() };
    }
    let parece_endereco = titulo
        .find("://")
        .map(|i| i > 0 && titulo[..i].chars().all(|c| c.is_ascii_alphabetic()))
        .unwrap_or(false);
    if titulo.is_empty()
        || titulo.starts_with(NOME_PADRAO)
        || parece_endereco
        || titulo.contains("haxys.com.br")
    {
        return NOME_PADRAO.to_string();
    }
    titulo.to_string()
}

/// Onde entra a aba nova na fila das do Flow: logo depois de quem abriu o link, ou no fim.
pub fn inserir_na_ordem(ordem: &[String], id: &str, depois_de: Option<&str>) -> Vec<String> {
    let mut nova = ordem.to_vec();
    match depois_de.and_then(|d| ordem.iter().position(|o| o == d)) {
        Some(i) => nova.insert(i + 1, id.to_string()),
        None => nova.push(id.to_string()),
    }
    nova
}

/// Quem assume a tela quando a aba ativa fecha: a da direita; sem ela, a da esquerda.
pub fn vizinha_ao_fechar(ordem: &[String], id: &str) -> Option<String> {
    let i = ordem.iter().position(|o| o == id)?;
    ordem
        .get(i + 1)
        .or_else(|| i.checked_sub(1).and_then(|j| ordem.get(j)))
        .cloned()
}

/// A última aba do Flow não fecha: é nela que mora a tela de ajustes do app.
pub fn pode_fechar(ordem: &[String], id: &str) -> bool {
    ordem.len() > 1 && ordem.iter().any(|o| o == id)
}

/// Ctrl+Tab e Ctrl+Shift+Tab: a próxima da fila, dando a volta.
pub fn vizinha_na_fila(ordem: &[String], id: &str, passo: i32) -> Option<String> {
    if ordem.is_empty() {
        return None;
    }
    let Some(i) = ordem.iter().position(|o| o == id) else {
        return ordem.first().cloned();
    };
    let n = ordem.len() as i32;
    let j = ((i as i32 + passo) % n + n) % n;
    ordem.get(j as usize).cloned()
}

#[cfg(test)]
mod testes {
    use super::*;

    fn v(xs: &[&str]) -> Vec<String> {
        xs.iter().map(|s| s.to_string()).collect()
    }

    #[test]
    fn ids_e_servico() {
        assert_eq!(id_de_aba_do_flow(1), "haxys");
        assert_eq!(id_de_aba_do_flow(3), "haxys:3");
        assert_eq!(servico_da_aba("haxys:3"), "haxys");
        assert!(eh_aba_do_flow("haxys:3"));
        assert!(eh_aba_do_flow("haxys"));
        assert!(!eh_aba_do_flow("haxyshub"));
        assert!(!eh_aba_do_flow("gemini"));
    }

    #[test]
    fn endereco_do_flow_e_pela_origem_exata() {
        let u = |s: &str| s.parse::<Url>().unwrap();
        assert!(eh_endereco_do_flow(&u("https://flow2.haxys.com.br/tarefas")));
        assert!(!eh_endereco_do_flow(&u("https://hub.haxys.com.br/")));
        assert!(!eh_endereco_do_flow(&u("http://flow2.haxys.com.br/")));
        assert!(!eh_endereco_do_flow(&u("https://flow2.haxys.com.br.evil.com/")));
    }

    #[test]
    fn nome_vem_da_trilha() {
        assert_eq!(nome_da_aba("Tarefas · Haxys Flow"), "Tarefas");
        assert_eq!(nome_da_aba(" · Haxys Flow"), "Haxys Flow");
        assert_eq!(nome_da_aba("Haxys Flow 2.0 | ERP"), "Haxys Flow");
        assert_eq!(nome_da_aba("https://flow2.haxys.com.br/x"), "Haxys Flow");
        assert_eq!(nome_da_aba("flow2.haxys.com.br/x"), "Haxys Flow");
        assert_eq!(nome_da_aba(""), "Haxys Flow");
        assert_eq!(nome_da_aba("Entrar"), "Entrar");
    }

    #[test]
    fn ordem_vizinhas_e_fechamento() {
        let o = v(&["haxys", "haxys:2"]);
        assert_eq!(inserir_na_ordem(&o, "haxys:3", Some("haxys")), v(&["haxys", "haxys:3", "haxys:2"]));
        assert_eq!(inserir_na_ordem(&o, "haxys:3", None), v(&["haxys", "haxys:2", "haxys:3"]));
        assert_eq!(inserir_na_ordem(&o, "haxys:3", Some("sumiu")), v(&["haxys", "haxys:2", "haxys:3"]));

        let o = v(&["a", "b", "c"]);
        assert_eq!(vizinha_ao_fechar(&o, "b").as_deref(), Some("c"));
        assert_eq!(vizinha_ao_fechar(&o, "c").as_deref(), Some("b"));
        assert_eq!(vizinha_ao_fechar(&v(&["a"]), "a"), None);

        assert!(pode_fechar(&o, "a"));
        assert!(!pode_fechar(&v(&["a"]), "a"));
        assert!(!pode_fechar(&o, "z"));

        assert_eq!(vizinha_na_fila(&o, "c", 1).as_deref(), Some("a"));
        assert_eq!(vizinha_na_fila(&o, "a", -1).as_deref(), Some("c"));
        assert_eq!(vizinha_na_fila(&o, "z", 1).as_deref(), Some("a"));
        assert_eq!(vizinha_na_fila(&[], "a", 1), None);
    }
}
