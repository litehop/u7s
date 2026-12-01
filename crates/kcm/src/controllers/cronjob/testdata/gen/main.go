// Generator for the "gen" rows of ../robfig_schedule.tsv: runs robfig/cron v3.0.1
// (cron.ParseStandard + Schedule.Next, as Kubernetes 1.37 cronjob does) over the cases below.
// Output rows are "category<TAB>gen:<case-id><TAB>spec<TAB>start<TAB>fire times|NONE|ERR".
package main

import (
	"fmt"
	"strings"
	"time"

	"github.com/robfig/cron/v3"
)

type gen struct {
	id, category, spec, start string
	n                         int
}

var cases = []gen{
	{"names-01", "names", `0 12 * JAN-MAR mon-fri`, "2012-07-09T23:35:00Z", 6},
	{"names-02", "names", `0 12 * jan,Mar,DEC SAT,sun`, "2012-07-09T23:35:00Z", 6},
	{"names-03", "names", `0 0 1 Jan-Mar/2 *`, "2012-07-09T23:35:00Z", 5},
	{"names-04", "names", `0 0 * * Sun-Tue`, "2012-07-09T23:35:00Z", 5},
	{"names-05", "names", `0 0 * * Fri/2`, "2012-07-09T23:35:00Z", 5},
	{"names-06", "names", `0 0 * * 0-6/3`, "2012-07-09T23:35:00Z", 5},
	{"ranges-07", "ranges", `1,,5 * * * *`, "2012-07-09T14:59:59Z", 4},
	{"ranges-08", "ranges", `+5 +3 * * *`, "2012-07-09T14:59:59Z", 3},
	{"ranges-09", "ranges", `*-5 * * * *`, "2012-07-09T14:59:59Z", 3},
	{"ranges-10", "ranges", `0 0 31 * *`, "2012-01-01T00:00:00Z", 8},
	{"ranges-11", "ranges", `0 0 29-31 2 *`, "2012-01-01T00:00:00Z", 4},
	{"ranges-12", "ranges", `59 23 31 12 *`, "2012-01-01T00:00:00Z", 3},
	{"ranges-13", "ranges", `* 5 * * * `, "2012-07-09T14:59:59Z", 3},
	{"ranges-14", "ranges", `,`, "2012-07-09T14:59:59Z", 1},
	{"domdow-15", "domdow", `0 0 1 * MON`, "2012-07-09T00:00:00Z", 10},
	{"domdow-16", "domdow", `0 0 1 * MON`, "2012-12-31T00:00:00Z", 6},
	{"domdow-17", "domdow", `0 0 13 * 5`, "2012-01-01T00:00:00Z", 10},
	{"domdow-18", "domdow", `0 0 */2 * Sun`, "2012-07-09T00:00:00Z", 8},
	{"domdow-19", "domdow", `0 0 1-31 * Mon`, "2012-07-09T00:00:00Z", 4},
	{"domdow-20", "domdow", `0 0 1,15 * 0-6`, "2012-07-09T00:00:00Z", 4},
	{"domdow-21", "domdow", `0 0 ? * Mon`, "2012-07-09T00:00:00Z", 4},
	{"domdow-22", "domdow", `0 0 5 * ?`, "2012-07-09T00:00:00Z", 4},
	{"domdow-23", "domdow", `0 0 */1 * Mon`, "2012-07-09T00:00:00Z", 4},
	{"domdow-24", "domdow", `0 0 31 * Mon`, "2012-02-01T00:00:00Z", 6},
	{"dst-gap-25", "dst-gap", `TZ=Europe/London 30 1 * * *`, "2024-03-29T00:00:00Z", 5},
	{"dst-gap-26", "dst-gap", `TZ=Europe/London 0 1 * * *`, "2024-03-29T00:00:00Z", 5},
	{"dst-gap-27", "dst-gap", `TZ=Europe/London 0 * * * *`, "2024-03-31T00:00:00Z", 4},
	{"dst-gap-28", "dst-gap", `TZ=Europe/London */30 * * * *`, "2024-03-31T00:00:00Z", 6},
	{"dst-gap-29", "dst-gap", `TZ=America/New_York 30 2 * * *`, "2024-03-09T12:00:00Z", 5},
	{"dst-gap-30", "dst-gap", `TZ=America/New_York 0 2 * * *`, "2024-03-09T12:00:00Z", 5},
	{"dst-gap-31", "dst-gap", `TZ=America/New_York 59 1 * * *`, "2024-03-09T12:00:00Z", 5},
	{"dst-gap-32", "dst-gap", `TZ=America/New_York 0 2 10-12 Mar *`, "2024-03-01T00:00:00Z", 5},
	{"dst-gap-33", "dst-gap", `TZ=America/New_York 0,30 1-3 10-12 Mar *`, "2024-03-01T00:00:00Z", 10},
	{"dst-gap-34", "dst-gap", `TZ=America/New_York 0 0-23/2 * * *`, "2024-03-10T00:00:00Z", 8},
	{"dst-gap-35", "dst-gap", `TZ=America/New_York @daily`, "2024-03-08T12:00:00Z", 4},
	{"dst-gap-36", "dst-gap", `TZ=Europe/London 0 0 * * *`, "2024-03-29T12:00:00Z", 4},
	{"dst-gap-37", "dst-gap", `TZ=Australia/Sydney 30 2 * * *`, "2024-10-04T12:00:00Z", 5},
	{"dst-gap-38", "dst-gap", `TZ=Australia/Lord_Howe */15 1-3 6 Oct *`, "2024-10-05T12:00:00Z", 10},
	{"dst-gap-39", "dst-gap", `TZ=America/Sao_Paulo 0 0 * * *`, "2018-11-02T12:00:00Z", 5},
	{"dst-gap-40", "dst-gap", `TZ=Asia/Tehran 30 0 * * *`, "2022-03-20T12:00:00Z", 5},
	{"dst-fold-41", "dst-fold", `TZ=Europe/London 30 1 * * *`, "2024-10-26T00:00:00Z", 5},
	{"dst-fold-42", "dst-fold", `TZ=Europe/London 0 1 * * *`, "2024-10-26T00:00:00Z", 5},
	{"dst-fold-43", "dst-fold", `TZ=Europe/London 0 * * * *`, "2024-10-27T00:00:00Z", 5},
	{"dst-fold-44", "dst-fold", `TZ=Europe/London */20 * * * *`, "2024-10-27T00:00:00Z", 10},
	{"dst-fold-45", "dst-fold", `TZ=Europe/London 0 2 * * *`, "2024-10-26T00:00:00Z", 4},
	{"dst-fold-46", "dst-fold", `TZ=Europe/London @daily`, "2024-10-25T12:00:00Z", 4},
	{"dst-fold-47", "dst-fold", `TZ=America/New_York 30 1 * * *`, "2024-11-02T12:00:00Z", 5},
	{"dst-fold-48", "dst-fold", `TZ=America/New_York 0,30 1 * * *`, "2024-11-02T12:00:00Z", 8},
	{"dst-fold-49", "dst-fold", `TZ=America/New_York 0 0-23/3 * * *`, "2024-11-03T00:00:00Z", 8},
	{"dst-fold-50", "dst-fold", `TZ=America/New_York 59 1 * * *`, "2024-11-02T12:00:00Z", 5},
	{"dst-fold-51", "dst-fold", `TZ=Australia/Lord_Howe */15 1-2 7 Apr *`, "2024-04-06T12:00:00Z", 12},
	{"dst-fold-52", "dst-fold", `TZ=Europe/London @every 30m`, "2024-10-27T00:00:00Z", 6},
	{"sequence-53", "sequence", `*/1 * * * *`, "2024-01-01T00:00:30Z", 10},
	{"sequence-54", "sequence", `0 * * * *`, "2024-01-01T00:00:30Z", 10},
	{"sequence-55", "sequence", `0 0 * * *`, "2024-01-01T00:00:30Z", 10},
	{"sequence-56", "sequence", `0 0 1 * *`, "2024-01-01T00:00:30Z", 15},
	{"sequence-57", "sequence", `0 0 29 2 *`, "2024-01-01T00:00:30Z", 4},
	{"sequence-58", "sequence", `0 0 29 2 *`, "2096-03-01T00:00:00Z", 1},
	{"sequence-59", "sequence", `0 0 29 2 *`, "2097-03-01T00:00:00Z", 1},
	{"sequence-60", "sequence", `*/7 */5 * * *`, "2024-01-01T00:00:30Z", 12},
	{"sequence-61", "sequence", `15,45 8-18/2 * * 1-5`, "2024-01-05T00:00:30Z", 12},
	{"sequence-62", "sequence", `0 0 * * 7`, "2024-01-01T00:00:00Z", 1},
	{"sequence-63", "sequence", `0 0 L * *`, "2024-01-01T00:00:00Z", 1},
	{"sequence-64", "sequence", `0 0 * * 5#2`, "2024-01-01T00:00:00Z", 1},
	{"sequence-65", "sequence", `0 0 15W * *`, "2024-01-01T00:00:00Z", 1},
	{"sequence-66", "sequence", `0 0 * * MON-FRI/2L`, "2024-01-01T00:00:00Z", 1},
	{"sequence-67", "sequence", `0 0 1 * * *`, "2024-01-01T00:00:00Z", 1},
	{"sequence-68", "sequence", `@Hourly`, "2024-01-01T00:00:00Z", 1},
	{"sequence-69", "sequence", `@reboot`, "2024-01-01T00:00:00Z", 1},
	{"sequence-70", "sequence", `@every`, "2024-01-01T00:00:00Z", 1},
	{"sequence-71", "sequence", `@every 1x`, "2024-01-01T00:00:00Z", 1},
	{"sequence-72", "sequence", `@every -5m`, "2024-01-01T00:00:00Z", 3},
	{"sequence-73", "sequence", `@every 5`, "2024-01-01T00:00:00Z", 1},
	{"dst-fold-74", "dst-fold", `TZ=America/New_York 0 1,2 * * *`, "2024-11-02T12:00:00Z", 14},
	{"dst-fold-75", "dst-fold", `TZ=America/New_York 0 1-3 * * *`, "2024-11-02T12:00:00Z", 14},
	{"dst-fold-76", "dst-fold", `TZ=America/New_York 0 */2 * * *`, "2024-11-02T12:00:00Z", 14},
	{"dst-fold-77", "dst-fold", `TZ=America/New_York */15 1-2 * * *`, "2024-11-02T12:00:00Z", 24},
	{"dst-fold-78", "dst-fold", `TZ=Europe/London 0 1,2 * * *`, "2024-10-26T12:00:00Z", 14},
	{"dst-fold-79", "dst-fold", `TZ=Europe/London 0 1-3 * * *`, "2024-10-26T12:00:00Z", 14},
	{"dst-fold-80", "dst-fold", `TZ=Europe/London 0 */2 * * *`, "2024-10-26T12:00:00Z", 14},
	{"dst-fold-81", "dst-fold", `TZ=Europe/London */15 1-2 * * *`, "2024-10-26T12:00:00Z", 24},
	{"dst-gap-82", "dst-gap", `TZ=America/New_York 0 1,2 * * *`, "2024-03-09T12:00:00Z", 14},
	{"dst-gap-83", "dst-gap", `TZ=America/New_York 0 1-3 * * *`, "2024-03-09T12:00:00Z", 14},
	{"dst-gap-84", "dst-gap", `TZ=America/New_York 0 */2 * * *`, "2024-03-09T12:00:00Z", 14},
	{"dst-gap-85", "dst-gap", `TZ=America/New_York */15 1-2 * * *`, "2024-03-09T12:00:00Z", 24},
	{"dst-gap-86", "dst-gap", `TZ=Europe/London 0 1,2 * * *`, "2024-03-30T12:00:00Z", 14},
	{"dst-gap-87", "dst-gap", `TZ=Europe/London 0 1-3 * * *`, "2024-03-30T12:00:00Z", 14},
	{"dst-gap-88", "dst-gap", `TZ=Europe/London 0 */2 * * *`, "2024-03-30T12:00:00Z", 14},
	{"dst-gap-89", "dst-gap", `TZ=Europe/London */15 1-2 * * *`, "2024-03-30T12:00:00Z", 24},
}

func main() {
	for _, c := range cases {
		start, err := time.Parse(time.RFC3339, c.start)
		if err != nil {
			panic(err)
		}
		want := "ERR"
		if s, err := cron.ParseStandard(c.spec); err == nil {
			var out []string
			t := start
			for len(out) < c.n {
				t = s.Next(t)
				if t.IsZero() {
					break
				}
				out = append(out, t.UTC().Format(time.RFC3339))
			}
			want = "NONE"
			if len(out) > 0 {
				want = strings.Join(out, ",")
			}
		}
		fmt.Printf("%s\tgen:%s\t%s\t%s\t%s\n", c.category, c.id, c.spec, c.start, want)
	}
}
