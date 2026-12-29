//! Rows without their type, so that one copy of code can serve every table.
use std::any::Any;
use std::rc::Rc;

pub type AnyRow = Rc<dyn Any>;

const WRONG: &str = "one row type for each table";

#[inline]
pub fn typed_ref<R: 'static>(row: &AnyRow) -> &R {
    (**row).downcast_ref().expect(WRONG)
}

#[inline]
pub fn typed<R: 'static>(row: AnyRow) -> Rc<R> {
    row.downcast().ok().expect(WRONG)
}
