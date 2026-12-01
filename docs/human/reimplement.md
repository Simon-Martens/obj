# Overall goal

We want to re implement ../objekte, or https://github.com/Simon-Martens/objekte; objekte is a prototype to prove performance of a new index and query system for structured data files; which is very good.

We will keep:
- the offered functionality
- most of the query language, almost all of it
- the index types: postings, sorts, FTS
- the main index data structures: sorted lists, binary trees (maybe we will do flat tables), bigram indexes, bitmaps (as leaves and data storage)
- the abstraction from a data file format: the index library is provided w/o a specific data file type in mind. Loaders can implement their files -- providing discovery, ingestion and scanning -- using a core provided helper with callbacks
- segementation of the index into configurable batches to make modifying the index easy


We will change:
- simplify the API and usage VERY much simplify
- kill the ascii bigrams, only unicode from the start
- the parts of the program: query engine/planning/execution, indexes, index storage backend, ingestion, change/update, segmetnation need clean programming sufaces (interfaces) to each other: so simplify and isolate parts and to be able to switch them out with different version
- coding style -- see tiger style
- better abstractions, we will have to see where our supported data types: date/time, numbers/floats, strings, enums, arrays, objects, booleans, null enter the picture. Are they required to make this work? Let's find out
- less lines of code (excl. tests and benchmarks, which are still important) 
- somehow the null, presence, emty field comparisons are weirdly implemented in objekte

It is important to:
- Keep close to the guardrails
- Inform the user about architectural decisions before they are being implemented
- Not to optimize for edge cases
- Make a real compact benchmark for query and index creation we can cheaply run after each step to catch regressions fast and easy

We can cosinder the old code for refernce about functionality and a few data types.
