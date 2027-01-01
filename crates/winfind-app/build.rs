fn main() {
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        let mut res = winresource::WindowsResource::new();
        res.set_icon("assets/winfind.ico");
        // `llvm-windres` ignora `#pragma code_page(65001)` do winresource; manter ASCII aqui evita mojibake no Gerenciador de Tarefas.
        res.set("FileDescription", "winfind - Launcher e indexador NTFS");
        res.set("ProductName", "winfind");
        res.set("CompanyName", "1155dosilicon");
        res.set("OriginalFilename", "winfind.exe");
        res.set("LegalCopyright", "No-OpenAI License 1.0, 1155dosilicon");
        res.compile().expect("falha ao embutir ícone do winfind");
    }
    println!("cargo:rerun-if-changed=assets/winfind.ico");
}
