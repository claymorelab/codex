use std::collections::HashMap;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;
use std::sync::RwLock;
use std::sync::Weak;

type Generations = RwLock<HashMap<String, u64>>;

// Marketplace add/remove can run without a PluginsManager. Share the counters
// with every live manager using the same home in this process.
static GENERATIONS: LazyLock<Mutex<HashMap<PathBuf, Weak<Generations>>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

pub(crate) fn for_home(home: &Path) -> Arc<Generations> {
    let home = home.canonicalize().unwrap_or_else(|_| home.to_path_buf());
    let mut registry = GENERATIONS
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    registry.retain(|_, generations| generations.strong_count() > 0);
    if let Some(generations) = registry.get(&home).and_then(Weak::upgrade) {
        return generations;
    }
    let generations = Arc::new(RwLock::default());
    registry.insert(home, Arc::downgrade(&generations));
    generations
}

pub(crate) fn note_marketplace_mutation(home: &Path, name: &str) {
    bump(&for_home(home), name);
}

pub(crate) fn bump(generations: &Generations, name: &str) {
    let mut generations = generations
        .write()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let generation = generations.entry(name.to_string()).or_default();
    *generation = generation.wrapping_add(1);
}
