use super::app::TextView;
use super::command::Request;
use super::details::File;

#[derive(Clone, Debug)]
pub struct Diff {
    pub view: TextView,
    pub request: Option<Request>,
    pub files: Result<Option<Vec<File>>, String>,
    pub selected_file: Option<String>,
    pub generation: u64,
    pub file_generation: u64,
}

impl Diff {
    pub fn new(view: TextView, request: Option<Request>, generation: u64) -> Self {
        Self {
            view,
            request,
            files: Ok(None),
            selected_file: None,
            generation,
            file_generation: 0,
        }
    }
}
