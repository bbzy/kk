#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SelectionKind {
    Revision,
    Commit,
    File,
    Operation,
}

#[derive(Clone, Debug)]
pub struct Selected {
    pub kind: SelectionKind,
    pub change_id: Option<String>,
    pub commit_id: Option<String>,
    pub file: Option<String>,
    pub operation_id: Option<String>,
}

#[derive(Debug, Default)]
pub struct State {
    pub highlighted: Option<Selected>,
    pub checked: Vec<Selected>,
    pub revset: String,
}
