/// Priority for config updates
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum ConfigUpdatePriority {
    FileWatcher = 1,  // Lowest priority - automatic file watching
    SignalReload = 2, // Medium priority - SIGHUP signal
    UserDirect = 3,   // Highest priority - direct API/command
}
