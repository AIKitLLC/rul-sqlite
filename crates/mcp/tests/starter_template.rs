//! A published crate cannot embed files from outside its directory, so the
//! starter template exists twice. Both copies must stay identical.

#[test]
fn embedded_starter_template_equals_the_plugin_template() {
    assert_eq!(
        include_str!("../best-practices.template.json"),
        include_str!("../../../integrations/rulite-codegraph-plugin/best-practices.template.json")
    );
}
