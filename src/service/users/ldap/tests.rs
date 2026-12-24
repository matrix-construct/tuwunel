use ldap3::parse_filter;

use super::named_filter;

#[test]
fn a_filter_is_narrowed_with_or_without_its_parentheses() {
	for (configured, narrowed) in [
		("(objectClass=*)", "(&(objectClass=*)(|(uid=Alice)(uid=alice)))"),
		("objectClass=person", "(&(objectClass=person)(|(uid=Alice)(uid=alice)))"),
		(
			"(&(objectClass=person)(cn={username}))",
			"(&(&(objectClass=person)(cn=alice))(|(uid=Alice)(uid=alice)))",
		),
	] {
		let filter = named_filter(configured, "uid", "Alice", "alice");

		assert_eq!(filter, narrowed);
		assert!(parse_filter(&filter).is_ok(), "{filter}");
	}
}

#[test]
fn a_name_cannot_extend_the_filter() {
	let filter = named_filter("(cn={username})", "uid", "a)(*", "a)(*");
	let name = r"a\29\28\2a";

	assert_eq!(filter, format!("(&(cn={name})(|(uid={name})(uid={name})))"));
	assert!(parse_filter(&filter).is_ok(), "{filter}");
}
