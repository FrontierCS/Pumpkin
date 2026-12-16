//! Replay a deterministic generator once for each legal sequence of choices.

#[derive(Default)]
pub(super) struct Choices {
    path: Vec<(usize, usize)>,
    cursor: usize,
}

impl Choices {
    pub(super) fn index(&mut self, len: usize) -> usize {
        assert_ne!(len, 0);
        if self.cursor == self.path.len() {
            self.path.push((0, len));
        }
        let (index, bound) = self.path[self.cursor];
        assert_eq!(len, bound, "choices changed while replaying a prefix");
        self.cursor += 1;
        index
    }

    fn next(&mut self) -> bool {
        assert_eq!(self.cursor, self.path.len());
        self.cursor = 0;
        while let Some((index, len)) = self.path.last_mut() {
            *index += 1;
            if *index < *len {
                return true;
            }
            self.path.pop();
        }
        false
    }
}

pub(super) fn all(mut replay: impl FnMut(&mut Choices)) -> usize {
    let mut choices = Choices::default();
    let mut count = 0;
    loop {
        replay(&mut choices);
        count += 1;
        if !choices.next() {
            return count;
        }
    }
}
