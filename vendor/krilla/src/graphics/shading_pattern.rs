use std::hash::Hash;
use std::sync::Arc;

use pdf_writer::{Chunk, Finish, Name, Ref};

use crate::chunk_container::ChunkContainerFn;
use crate::geom::Transform;
use crate::graphics::shading_function::{GradientProperties, ShadingFunction};
use crate::replay::{Link, Piece};
use crate::resource;
use crate::resource::Resourceable;
use crate::serialize::{Cacheable, SerializeContext};
use crate::util::Deferred;

#[derive(Debug, PartialEq)]
struct Repr {
    shading_function: ShadingFunction,
    shading_transform: Transform,
    // Not written. Keeps equal gradients in different pattern cells apart.
    cell: Option<Transform>,
}

impl Eq for Repr {}

impl Hash for Repr {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.shading_function.hash(state);
        self.shading_transform.hash(state);
        self.cell.hash(state);
    }
}

#[derive(Debug, Hash, Eq, PartialEq, Clone)]
pub(crate) struct ShadingPattern(Arc<Repr>);

impl ShadingPattern {
    pub fn new(gradient_properties: GradientProperties, shading_transform: Transform, cell: Option<Transform>) -> Self {
        Self(Arc::new(Repr {
            // CTM doesn't need to be included to calculate the domain of the shading function
            shading_function: ShadingFunction::new(gradient_properties, false),
            shading_transform,
            cell,
        }))
    }
}

impl Cacheable for ShadingPattern {
    fn chunk_container(&self) -> ChunkContainerFn {
        |cc| &mut cc.patterns
    }

    fn serialize(self, sc: &mut SerializeContext, root_ref: Ref) -> Deferred<Chunk> {
        let mut chunk = Chunk::new();

        let shading_ref = sc.register_cacheable(self.0.shading_function.clone());
        let mut shading_pattern = chunk.shading_pattern(root_ref);
        shading_pattern.pair(Name(b"Shading"), shading_ref);
        let matrix = self.0.shading_transform.to_pdf_transform();
        if let [0.75, 0., 0., -0.75, x, y] = matrix {
            // The ordinary CSS print transform places the shader in PDF points.
            // Preserve Skia's scalar spelling for readers composing in f64.
            use crate::content::GlyphNumber as Scalar;
            let mut values = shading_pattern.insert(Name(b"Matrix")).array();
            values.items([0.75_f32, 0., 0., -0.75]);
            values.item(Scalar(x)).item(Scalar(y));
        } else {
            shading_pattern.matrix(matrix);
        }

        shading_pattern.finish();

        Deferred::new(|| chunk)
    }

    fn piece(self, sc: &mut SerializeContext) -> Option<Piece> {
        let ramp = sc.register_cacheable(self.0.shading_function.clone());
        Some(Piece::Shade(Link(ramp), self.0.shading_transform.to_pdf_transform()))
    }
}

impl Resourceable for ShadingPattern {
    type Resource = resource::Pattern;
}
