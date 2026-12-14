use ai_bot_client::{BuiltinPreset, Colourscheme};

fn main() {
    let scheme = Colourscheme::builtin(BuiltinPreset::Bamboo);
    println!(
        "ai-bot-desktop shell ready (default colourscheme: {}; GPUI UI arrives in M3)",
        scheme.name
    );
}
