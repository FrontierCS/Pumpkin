//! Boundary, LRU ordering, tie-breaking, and hold tests for [`engine::prune::collect`].

use std::cell::{Cell, RefCell};
use std::collections::BTreeMap;

use containerd::MANIFEST_MEDIA_TYPES as MANIFEST_TYPES;
use engine::prune::{self, Collected, Disk, Held, ImageStore, ListedImage, StoredImage};
use expect_test::{Expect, expect};
use schema::ir::Image;

fn image(digit: char) -> Image {
    Image::try_from(format!("sha256:{}", digit.to_string().repeat(64))).unwrap()
}

fn tag(digit: char) -> String {
    format!("pumpkin/task:{}", digit.to_string().repeat(64))
}

struct FakeStore {
    size_bytes: u64,
    free_bytes: Cell<u64>,
    images: RefCell<BTreeMap<String, (Image, u64)>>,
    deleted: RefCell<Vec<String>>,
}

impl FakeStore {
    fn disk(&self) -> Disk {
        Disk {
            size_bytes: self.size_bytes,
            free_bytes: self.free_bytes.get(),
        }
    }
}

impl ImageStore for FakeStore {
    fn get_image(&self, name: &str) -> Result<Option<StoredImage>, String> {
        Ok(self.images.borrow().get(name).map(|(d, sz)| StoredImage {
            digest: d.as_str().to_owned(),
            size_bytes: *sz,
        }))
    }

    fn list_images(&self) -> Result<Vec<ListedImage>, String> {
        Ok(self
            .images
            .borrow()
            .iter()
            .map(|(name, (d, _))| ListedImage {
                name: name.clone(),
                digest: d.as_str().to_owned(),
                media_type: MANIFEST_TYPES[0].to_owned(),
            })
            .collect())
    }

    fn delete_image(&self, name: &str) -> Result<(), String> {
        self.deleted.borrow_mut().push(name.to_owned());
        if let Some((_, sz)) = self.images.borrow_mut().remove(name) {
            let next = self
                .free_bytes
                .get()
                .saturating_add(sz)
                .min(self.size_bytes);
            self.free_bytes.set(next);
        }
        Ok(())
    }
}

type Case<'a> = (
    &'a str,
    (u64, u64),
    &'a [(char, u64, Option<u32>)],
    &'a str,
    &'a str,
);

fn run_case(case: Case<'_>, other_tag: char) -> String {
    let (name, (size_bytes, free_bytes), specs, by_id, by_tag) = case;
    let mut images = BTreeMap::new();
    let mut tag_to_digit = BTreeMap::new();
    for &(digit, bytes, _) in specs {
        let tag_name = if digit == other_tag {
            format!("pumpkin/other:{digit}")
        } else {
            tag(digit)
        };
        tag_to_digit.insert(tag_name.clone(), digit);
        images.insert(tag_name, (image(digit), bytes));
    }
    let store = FakeStore {
        size_bytes,
        free_bytes: Cell::new(free_bytes),
        images: RefCell::new(images),
        deleted: RefCell::new(Vec::new()),
    };
    let held = Held {
        images: by_id.chars().map(image).collect(),
        tags: by_tag.chars().map(tag).collect(),
    };
    let last_used = |used: &Image| {
        specs
            .iter()
            .find(|&&(d, ..)| image(d) == *used)
            .and_then(|&(_, _, t)| t)
    };
    let outcome = prune::collect(&store, || Ok(store.disk()), last_used, &held).unwrap();
    let deleted = store.deleted.borrow();
    let removed = if deleted.is_empty() {
        "nothing".to_owned()
    } else {
        deleted
            .iter()
            .map(|t| tag_to_digit[t].to_string())
            .collect::<Vec<_>>()
            .join(" ")
    };
    match outcome {
        Collected::NotFull => {
            assert!(
                deleted.is_empty(),
                "a store that isn't full loses no image, but these were deleted: {deleted:?}"
            );
            format!("{name}: not full, removes {removed}")
        }
        Collected::Pruned { removed: count } => {
            assert_eq!(
                count,
                deleted.len(),
                "the prune counts each image it deletes"
            );
            format!(
                "{name}: removes {removed}, {} bytes free",
                store.disk().free_bytes
            )
        }
    }
}

fn check(cases: &[Case<'_>], other_tag: char, expect: &Expect) {
    let lines: Vec<String> = cases.iter().map(|&c| run_case(c, other_tag)).collect();
    expect.assert_eq(&lines.join("\n"));
}

#[test]
fn collect_boundaries_lru_and_holds() {
    let other_tagged: &[(char, u64, Option<u32>)] = &[('e', 30_000, None)];
    let four: &[(char, u64, Option<u32>)] = &[
        ('d', 10_000, Some(3)),
        ('c', 10_000, Some(2)),
        ('b', 10_000, Some(1)),
        ('a', 10_000, None),
    ];
    check(
        &[
            ("at the high mark", (100_000, 20_000), four, "", ""),
            ("past it", (100_000, 19_000), four, "", ""),
            ("past it, b live", (100_000, 19_000), four, "b", ""),
            ("past it, a and c held", (100_000, 19_000), four, "", "ac"),
            ("past it, a live, b held", (100_000, 19_000), four, "a", "b"),
            ("all used, but a live", (100_000, 0), four, "bcd", ""),
            ("all used, all held", (100_000, 0), four, "", "abcd"),
            ("held tag absent", (100_000, 19_000), other_tagged, "", "e"),
            (
                "other tag, held by its ID",
                (100_000, 19_000),
                other_tagged,
                "e",
                "",
            ),
            (
                "ties",
                (100_000, 19_000),
                &[
                    ('f', 30_000, Some(1)),
                    ('e', 5_000, Some(1)),
                    ('c', 5_000, None),
                    ('a', 5_000, None),
                ],
                "",
                "",
            ),
            (
                "one large",
                (100_000, 19_000),
                &[('b', 1_000, None), ('a', 50_000, None)],
                "",
                "",
            ),
            ("no images", (100_000, 0), &[], "", ""),
        ],
        'e',
        &expect![[r#"
            at the high mark: not full, removes nothing
            past it: removes a b c, 49000 bytes free
            past it, b live: removes a c d, 49000 bytes free
            past it, a and c held: removes b d, 39000 bytes free
            past it, a live, b held: removes c d, 39000 bytes free
            all used, but a live: removes a, 10000 bytes free
            all used, all held: removes nothing, 0 bytes free
            held tag absent: removes e, 49000 bytes free
            other tag, held by its ID: removes nothing, 19000 bytes free
            ties: removes a c e f, 64000 bytes free
            one large: removes a, 69000 bytes free
            no images: removes nothing, 0 bytes free"#]],
    );
}
