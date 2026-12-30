//! Finding out in which order a program goes through a folder, to know what it needs next.

use crate::index::{Entry, fold};
use std::{cmp::Ordering, collections::HashMap};

/// Files this close to each other in an order belong together. Programs that read several at once
/// don't open them exactly in order.
const NEAR: usize = 24;
/// By name like computers do it, by name like people do it, and by the usual columns.
const ORDERS: usize = 6;
/// In a larger folder, only the first order is looked at, because the others take too long.
const MANY: usize = 20_000;

/// How a program goes through a folder.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Course {
    order: usize,
    backwards: bool,
}

/// The files of a folder, in every order that is likely.
pub struct Listing<T> {
    orders: Vec<Vec<i64>>,
    /// Something about each file, and its place in those orders.
    files: HashMap<i64, (T, [usize; ORDERS])>,
}

impl<T> Listing<T> {
    pub fn new(files: &[Entry], about: impl Fn(&Entry) -> T) -> Self {
        let plain: Vec<String> = files.iter().map(|file| fold(&file.item.name)).collect();
        let natural: Vec<String> = plain.iter().map(|name| natural(name)).collect();
        let kind = |at: usize| plain[at].rsplit_once('.').map_or("", |(_, end)| end);
        let sorted = |compare: &dyn Fn(usize, usize) -> Ordering| {
            let mut order: Vec<usize> = (0..files.len()).collect();
            order.sort_by(|&a, &b| compare(a, b).then_with(|| natural[a].cmp(&natural[b])));
            order
        };
        let item = |at: usize| &files[at].item;
        let mut orders = vec![sorted(&|a, b| plain[a].cmp(&plain[b]))];
        if files.len() <= MANY {
            orders.extend([
                sorted(&|_, _| Ordering::Equal),
                sorted(&|a, b| item(a).written.cmp(&item(b).written)),
                sorted(&|a, b| item(a).created.cmp(&item(b).created)),
                sorted(&|a, b| item(a).size.cmp(&item(b).size)),
                sorted(&|a, b| kind(a).cmp(kind(b))),
            ]);
        }
        let mut places = vec![[0; ORDERS]; files.len()];
        for (number, order) in orders.iter().enumerate() {
            for (place, &file) in order.iter().enumerate() {
                places[file][number] = place;
            }
        }
        let ids = |order: Vec<usize>| order.into_iter().map(|at| files[at].id).collect();
        Self {
            orders: orders.into_iter().map(ids).collect(),
            files: files
                .iter()
                .zip(places)
                .map(|(file, places)| (file.id, (about(file), places)))
                .collect(),
        }
    }

    pub fn about(&self, file: i64) -> Option<&T> {
        self.files.get(&file).map(|(about, _)| about)
    }

    fn places(&self, files: &[i64], order: usize) -> Vec<usize> {
        let known = files.iter().filter_map(|file| self.files.get(file));
        known.map(|(_, places)| places[order]).collect()
    }

    /// Finds the order in which the files that were opened last are closest together. The newest
    /// one is at the end. `before` is what to go by if they don't show it.
    pub fn course(&self, recent: &[i64], before: Course) -> Option<Course> {
        let distance = |order: usize| -> usize {
            let places = self.places(recent, order);
            let nearest = |at: usize| {
                let others = places.iter().enumerate().filter(|(other, _)| *other != at);
                let distances = others.map(|(_, place)| place.abs_diff(places[at]));
                distances.min().unwrap_or(NEAR).min(NEAR + 1)
            };
            (0..places.len()).map(nearest).sum()
        };
        let orders = (0..self.orders.len()).map(|order| (distance(order), order));
        let (distance, order) =
            orders.min_by_key(|&(distance, order)| (distance, order != before.order))?;
        if recent.len() > 1 && distance > recent.len() * NEAR / 2 {
            return None;
        }
        // Whether the places go up or down, more or less.
        let near = self.near(recent, order);
        let middle = near.len() as i64 - 1;
        let steps = near.iter().enumerate();
        let slope: i64 = steps
            .map(|(at, &place)| (2 * at as i64 - middle) * place as i64)
            .sum();
        let backwards = match slope.cmp(&0) {
            Ordering::Less => true,
            Ordering::Equal => before.backwards,
            Ordering::Greater => false,
        };
        Some(Course { order, backwards })
    }

    /// The places of those files that are close to the newest one, which is included.
    fn near(&self, recent: &[i64], order: usize) -> Vec<usize> {
        let mut places = self.places(recent, order);
        if let Some(&newest) = places.last() {
            places.retain(|place| place.abs_diff(newest) <= NEAR);
        }
        places
    }

    /// Whether the newest file is far away from all others.
    pub fn is_elsewhere(&self, recent: &[i64], course: Course) -> bool {
        recent.len() > 1 && self.near(recent, course.order).len() == 1
    }

    /// The files between those that were opened last, near the newest one.
    pub fn between(&self, recent: &[i64], course: Course) -> &[i64] {
        let near = self.near(recent, course.order);
        match (near.iter().min(), near.iter().max()) {
            (Some(&first), Some(&last)) => &self.orders[course.order][first..=last],
            _ => &[],
        }
    }

    /// Everything from there on, or from the newest file on.
    pub fn onwards(
        &self,
        recent: &[i64],
        course: Course,
        from_newest: bool,
    ) -> Box<dyn Iterator<Item = i64> + '_> {
        let mut near = self.near(recent, course.order);
        if from_newest {
            near.drain(..near.len().saturating_sub(1));
        }
        let order = &self.orders[course.order];
        if course.backwards {
            let last = near.iter().max().map_or(0, |&last| last + 1);
            Box::new(order[..last].iter().rev().copied())
        } else {
            let first = near.iter().min().map_or(order.len(), |&first| first);
            Box::new(order[first..].iter().copied())
        }
    }
}

/// Makes "2" come before "10", like Explorer does.
pub fn natural(name: &str) -> String {
    let mut key = String::with_capacity(name.len() + 8);
    let mut rest = name;
    while let Some(at) = rest.find(|c: char| c.is_ascii_digit()) {
        key.push_str(&rest[..at]);
        rest = &rest[at..];
        let end = rest.find(|c: char| !c.is_ascii_digit());
        let (number, after) = rest.split_at(end.unwrap_or(rest.len()));
        let number = number.trim_start_matches('0');
        key.push('0');
        // No name is longer than 255, so this is always a character.
        key.push(char::from_u32(number.len() as u32).unwrap_or_default());
        key.push_str(number);
        rest = after;
    }
    key + rest
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::index::Item;

    fn files(count: i64) -> Vec<Entry> {
        // The dates go through the names in steps of 7, and the sizes in steps of 11.
        let file = |id: i64| Entry {
            id,
            parent: 1,
            item: Item {
                name: format!("IMG {id}.{}", if id % 3 == 0 { "png" } else { "jpg" }),
                attrs: 0,
                size: (id * 11 % count) as u64,
                created: 5,
                accessed: 0,
                written: (id * 7 % count) as u64,
                changed: 0,
            },
            listed: 0,
            stamp: 0,
        };
        (0..count).map(file).collect()
    }

    fn next(listing: &Listing<()>, recent: &[i64]) -> Vec<i64> {
        let course = listing.course(recent, Course::default()).unwrap();
        listing
            .onwards(recent, course, true)
            .skip(1)
            .take(5)
            .collect()
    }

    #[test]
    fn finds_the_order_from_a_few_files() {
        let count = 400;
        let mut files = files(count);
        let listing = Listing::new(&files, |_| ());
        assert_eq!(next(&listing, &[8, 9, 10]), [11, 12, 13, 14, 15]);
        assert_eq!(next(&listing, &[10, 9, 8]), [7, 6, 5, 4, 3]);
        for by_size in [false, true] {
            files.sort_by_key(|f| if by_size { f.item.size } else { f.item.written });
            let ids: Vec<i64> = files.iter().map(|file| file.id).collect();
            assert_eq!(next(&listing, &ids[50..53]), ids[53..58]);
            // Several at once are not opened exactly in order.
            let mixed = [53, 50, 54, 51, 55, 56, 52, 60].map(|at: usize| ids[at]);
            assert_eq!(next(&listing, &mixed), ids[61..66]);
            let back: Vec<i64> = ids[295..303].iter().rev().copied().collect();
            let before: Vec<i64> = ids[290..295].iter().rev().copied().collect();
            assert_eq!(next(&listing, &back), before);
        }
    }

    #[test]
    fn goes_on_where_the_program_went() {
        let files = files(400);
        let listing = Listing::new(&files, |_| ());
        let recent = [20, 21, 22, 23, 24, 300];
        let course = listing.course(&recent, Course::default()).unwrap();
        assert!(listing.is_elsewhere(&recent, course));
        assert_eq!(listing.onwards(&recent, course, false).nth(1), Some(301));
        let recent = [22, 23, 24, 300, 302];
        let course = listing.course(&recent, Course::default()).unwrap();
        assert!(!listing.is_elsewhere(&recent, course));
        assert_eq!(listing.between(&recent, course), [300, 301, 302]);
        // Nothing can be expected of a program that jumps around.
        let recent = [5, 200, 90, 333, 140];
        assert_eq!(listing.course(&recent, Course::default()), None);
    }

    #[test]
    fn puts_numbers_in_names_in_order() {
        let mut names = ["a10b", "a2b", "a", "a02c", "a1", "b", "a10a", "7", "a2"];
        names.sort_by_key(|name| natural(name));
        assert_eq!(
            names,
            ["7", "a", "a1", "a2", "a2b", "a02c", "a10a", "a10b", "b"]
        );
    }
}
