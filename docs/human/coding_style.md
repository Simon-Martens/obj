# Rules
- Comment all structs
- Comment all gotchas and difficult places
- Divide each crate into it#s main parts as modules (such as query/ index/ helpers/ ingestion/ segmentation/ storage/ etc.)
- All tests in seperate .test.rs files
- make emopty vertical lines a point

# Backwards compat
We do not need to keep backwards compatibilitz as this is in active development. It does not matter right now if old indexes are broken. Do not preserve legacy code paths, jsut because an earlier version of the program did do things differently.
