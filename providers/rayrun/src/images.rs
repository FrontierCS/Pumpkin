//! Publishing a role's image to rayrun, as rayrun's OCI import takes it.
//!
//! The engine has the image by its manifest digest. The provider names it by that digest and the
//! attach port, so a later publish of the same image finds rayrun's copy; otherwise it saves the
//! image as a Docker archive and has rayrun import that.

use engine::Platform;
use provider::{ImageRef, PublishError};
use schema::ir::Image;

use crate::Rayrun;

/// Publishes `image` to rayrun, and returns rayrun's reference to it, reusing an image that
/// rayrun holds under the name this provider gives the digest.
pub(super) fn publish(
    rayrun: &Rayrun<'_>,
    image: &Image,
    interrupted: &dyn Fn() -> bool,
) -> Result<ImageRef, PublishError> {
    // rayrun runs `sandboxd`'s platform alone.
    rayrun.engine.check_platform(
        image,
        &Platform::sandboxd(),
        "rayrun sandboxes run",
        interrupted,
    )?;
    let prefix = rayrun.settings.image_prefix.as_str();
    let port = rayrun.settings.attach_port.get();
    // 96 bits of the manifest digest and the attach port: enough that two images never share a
    // name, and short enough for a 31-character prefix within rayrun's 64 characters.
    let name = format!("{prefix}-{port}-{}", &image.hex()[..24]);
    if let Some(reference) = rayrun
        .client
        .image_named(&name)
        .map_err(PublishError::Failed)?
    {
        return Ok(ImageRef::from(reference));
    }
    let file = rayrun.engine.save(image, interrupted)?;
    let reference = rayrun
        .client
        .import(&name, image.as_str(), port, file, interrupted)?;
    Ok(ImageRef::from(reference))
}
