//! Validate the entire staged graph, including cycles below the edited issue.
use super::*;
use std::collections::HashMap;

#[derive(Default)]
struct Issue {
    duplicate: Option<usize>,
    parent: Option<usize>,
    children: Vec<usize>,
    explicit: Vec<usize>,
}

pub(super) fn validate(db: &Connection) -> Result<()> {
    // Index only endpoints. Keep each duplicate hop until after the cycle check.
    let mut ids = HashMap::new();
    let mut issues = Vec::new();
    let index = |issues: &mut Vec<Issue>, ids: &mut HashMap<String, usize>, id: String| {
        *ids.entry(id).or_insert_with(|| {
            issues.push(Issue::default());
            issues.len() - 1
        })
    };
    let mut stmt = db.prepare(
        "SELECT dependent, prerequisite, 'explicit' FROM issue_blockers
         UNION ALL SELECT parent, child, 'child' FROM issue_parents
         UNION ALL SELECT id, duplicate_of, 'duplicate' FROM issues WHERE duplicate_of IS NOT NULL",
    )?;
    let mut rows = stmt.query([])?;
    while let Some(row) = rows.next()? {
        let from = index(&mut issues, &mut ids, row.get(0)?);
        let to = index(&mut issues, &mut ids, row.get(1)?);
        match row.get::<_, String>(2)?.as_str() {
            "child" => {
                issues[from].children.push(to);
                issues[to].parent = Some(from);
            }
            "duplicate" => issues[from].duplicate = Some(to),
            "explicit" => issues[from].explicit.push(to),
            _ => unreachable!("literal relation kind"),
        }
    }
    let roots = canonical_ids(&issues)?;
    check_self_links(&issues, &roots)
}

// Each issue has a second vertex for its inherited prerequisites. Following
// these vertices upwards can only lead to an explicit prerequisite. Child
// and duplicate edges leave the issue vertex only. This represents every
// path in issue_dependencies without expanding ancestor/descendant pairs.
fn canonical_ids(issues: &[Issue]) -> Result<Vec<usize>> {
    let n = issues.len();
    let mut edges = vec![Vec::new(); 2 * n];
    let mut incoming = vec![0usize; 2 * n];
    let mut link = |from: usize, to: usize| {
        edges[from].push(to);
        incoming[to] += 1;
    };
    for (i, issue) in issues.iter().enumerate() {
        link(i, n + i);
        for &child in &issue.children {
            link(i, child);
            link(n + child, n + i);
        }
        for &target in &issue.explicit {
            link(n + i, target);
        }
        if let Some(target) = issue.duplicate {
            link(i, target);
        }
    }

    let mut order: Vec<_> = (0..2 * n).filter(|&i| incoming[i] == 0).collect();
    let mut cursor = 0;
    while let Some(&i) = order.get(cursor) {
        cursor += 1;
        for &target in &edges[i] {
            incoming[target] -= 1;
            if incoming[target] == 0 {
                order.push(target);
            }
        }
    }
    if order.len() != 2 * n {
        return Err(Error::Invalid("relation would create a cycle"));
    }

    // In reverse topological order each duplicate target already has a root.
    let mut roots: Vec<_> = (0..n).collect();
    for i in order.into_iter().rev().filter(|&i| i < n) {
        if let Some(target) = issues[i].duplicate {
            roots[i] = roots[target];
        }
    }
    Ok(roots)
}

// Walk the parent forest iteratively. Count prerequisites on the current
// path so overlapping declarations survive leaving a subtree. Never pass a
// parent's child dependencies to its descendants.
fn check_self_links(issues: &[Issue], roots: &[usize]) -> Result<()> {
    let mut active = vec![0usize; issues.len()];
    let mut stack: Vec<_> = issues
        .iter()
        .enumerate()
        .filter(|(_, issue)| issue.parent.is_none())
        .map(|(i, _)| (i, false))
        .collect();
    while let Some((i, leaving)) = stack.pop() {
        let issue = &issues[i];
        if leaving {
            for &target in &issue.explicit {
                active[roots[target]] -= 1;
            }
            continue;
        }
        for &target in &issue.explicit {
            active[roots[target]] += 1;
        }
        if active[roots[i]] > 0 || issue.parent.is_some_and(|p| roots[p] == roots[i]) {
            return Err(Error::Invalid(
                "a blocker resolves to its own canonical issue",
            ));
        }
        stack.push((i, true));
        stack.extend(issue.children.iter().map(|&child| (child, false)));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_hierarchy_with_distinct_prerequisites_and_duplicate_chain() -> anyhow::Result<()> {
        let db = Connection::open_in_memory()?;
        // Ten thousand levels imply 50,005,000 explicit/inherited rows.
        // Exercise the actual validator without depending on a wall-clock limit.
        db.execute_batch(
            "CREATE TABLE issues(id TEXT PRIMARY KEY, duplicate_of TEXT);
             CREATE TABLE issue_parents(child TEXT PRIMARY KEY, parent TEXT);
             CREATE TABLE issue_blockers(dependent TEXT, prerequisite TEXT);
             CREATE TEMP TABLE levels AS WITH RECURSIVE nums(i) AS (
                VALUES(1) UNION ALL SELECT i+1 FROM nums WHERE i<10000
             ) SELECT i FROM nums;
             INSERT INTO issues SELECT 'c'||i,NULL FROM levels;
             INSERT INTO issues SELECT 'p'||i,CASE WHEN i>1 THEN 'p'||(i-1) END FROM levels;
             INSERT INTO issue_parents SELECT 'c'||i,'c'||(i-1) FROM levels WHERE i>1;
             INSERT INTO issue_blockers SELECT 'c'||i,'p'||i FROM levels;",
        )?;
        validate(&db)?;
        // Leave only inherited blockers on the leaf. Its duplicate target
        // shares a canonical root with them but creates no directed cycle.
        db.execute("DELETE FROM issue_blockers WHERE dependent='c10000'", [])?;
        db.execute("UPDATE issues SET duplicate_of='p1' WHERE id='c10000'", [])?;
        assert!(matches!(
            validate(&db),
            Err(Error::Invalid(
                "a blocker resolves to its own canonical issue"
            ))
        ));
        db.execute("UPDATE issues SET duplicate_of=NULL WHERE id='c10000'", [])?;
        db.execute("INSERT INTO issue_blockers VALUES('p1','c10000')", [])?;
        assert!(matches!(
            validate(&db),
            Err(Error::Invalid("relation would create a cycle"))
        ));
        Ok(())
    }
}
