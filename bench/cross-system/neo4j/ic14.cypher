// Cypher translation of bench/ldbc-queries/ic14.toml for Neo4j 5.
//
// Source-of-truth: bench/ldbc-queries/ic14.toml. Trusted connection
// paths (v1): every shortest knows-path between two persons, weighted
// by the replies exchanged along it: 1.0 per comment by one endpoint
// of a step replying to a post by the other, 0.5 per comment replying
// to a comment, both directions.
//
// Neo4j-specific divergences (see DIVERGENCES.md):
//   - `ALL SHORTEST (p1)~[:knows]~*(p2)` → `allShortestPaths(... -[:knows*0..]- ...)`.
//   - The toml sums over every knows-adjacent ordered pair of persons
//     on the path (`pe1 IN NODES(path) AND pe2 IN NODES(path)`). On a
//     shortest path only consecutive persons can know each other (a
//     shortcut would make the path shorter), so this walks the path's
//     steps and counts both directions of each, which is the same set
//     of pairs.
//   - Each VALUE { OPTIONAL MATCH ... RETURN COUNT(c) * w } → a COUNT { }
//     subquery per direction; `GROUP BY path` → one CALL per path.
//   - `[n IN NODES(path) | n.id]` is the same list comprehension.
MATCH path = allShortestPaths((p1:Person {id: $person1Id})-[:knows*0..]-(p2:Person {id: $person2Id}))
CALL (path) {
  UNWIND relationships(path) AS r
  WITH startNode(r) AS a, endNode(r) AS b
  RETURN 1.0 * sum(
           COUNT { (a)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Post)-[:hasCreator]->(b) }
         + COUNT { (b)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Post)-[:hasCreator]->(a) }
         + 0.5 * COUNT { (a)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Comment)-[:hasCreator]->(b) }
         + 0.5 * COUNT { (b)<-[:hasCreator]-(:Comment)-[:replyOf]->(:Comment)-[:hasCreator]->(a) }
         ) AS pathWeight
}
RETURN [n IN nodes(path) | n.id] AS personIdsInPath, pathWeight
ORDER BY pathWeight DESC
