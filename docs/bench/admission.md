# A wait for admission

`shikumi-bench bar admission --records … --traces … --cores …` reads each wait for admission of 1 ms
or more on a timed Shikumi build's critical path, from the job's kept traces and its cores record.
It names the waiter's height and when it asked. A trace before 15.3 records no heights, and every
height then reads as unrecorded.

## What it waited behind

Every other unit holding an admission over the wait is listed with its height against the waiter's
and whether it held an open place or a lead place, a lead place with the line it was granted
against. Each holder's time over the wait is split by where it was: waiting for its place, setting
up until it asked for a build slot, set up and waiting for the slot, or in the slot. Each holder
also gives its whole setup, from its place to its ask for a slot, and the holders set up and shorter
than the waiter have their setups summed.

The wait itself is split by what it waited behind. A build's open places are the most open
admissions its units held at once, since the trace doesn't name them, and the engine has as many
lead places. The queue grants an open place first, and a lead place only to a waiter strictly above
the line. So an instant with every open place held is shared evenly among the holders of the places
the waiter could take: the open places', and the lead places' too where it's above the line and
they're all held.

Each share goes to its holder's state then: set up and shorter than the waiter,
set up and as tall or taller, set up with a height unrecorded, waiting for a place or setting up, or
in a slot. An instant with every open place held and a lead place free, where the line or the
waiter's height isn't recorded, is its own part, since the trace can't say whether the waiter could
take it. A stretch with a place it could take free waited behind no holder: it's its own part where
it ends in another unit's grant, a place handed on to a more urgent waiter, and the remainder
otherwise. The parts and the remainder add up to the wait.

## What moved while it waited

Each admission granted to another unit during the wait is listed with its height and whether it
asked before or after the waiter. Each admission given back is set beside the build slot whose
release let its holder take one and the grant it went to next. The build slots over the wait are
given as slot-ms busy and slot-ms free, and the machine's stall on I/O, CPU and memory comes from
the cores samples around the wait.

Three readings say what the slots did meanwhile. The build slots granted during the wait to units
shorter than the waiter are named, with when. The waiter's time from its admission to its own slot
is given. And the time every build slot was held by a unit at least as tall as the waiter is
counted: an admission granted then would have waited for a slot anyway, so that part of the wait
is the slots', not admission's.

## Against the queue's rules

Each wait is judged against three promises of
[the admission queue](../architecture/scheduling.md), and every break is named a defect:

- An admission granted during the wait to a unit shorter than the waiter, at an instant a lead place
  was free, is listed with the line then. With the waiter strictly above the line, the queue would
  have given the waiter the free lead place in the same pass, so the grant is a defect. With the
  waiter at or below the line, it isn't.
- A holder's lead place is set against its line: the least height among the build's units holding
  an open place at its grant, give-backs at that instant first. A lead place held at or below its
  line is a defect.
- A holder set up under more than one admission is a defect, since nothing takes an admission back.
  A unit sets up under an admission when it takes its place for unit work inside it; the place it
  takes again as its process exits comes after its slot, outside every admission.

The trace holds one build, so the line is that build's. A lead place granted with none of the
build's units on an open place, or against a holder with no height, isn't judged and is counted
apart. The build's lead places are as many as its build slots, the most its units held at once.

After the totals, a `setups` line for each timed build names every unit it set up more than once,
whether or not a wait on the critical path held it.

## Each row's total

After the waits, a `total` line for each row adds its waits up over all its rounds, then one for
each round. It counts the waits, sums their length and their split, and counts the shorter holders
set up over them with their setups. A holder is one hold, its build's unit and the grant it held
from, so a hold that several waits sat behind counts its setup once. Summing the per-wait lines by
hand counts it once per wait. The total also sums the time the slots were held by units at least as
tall, and counts each judgment against the queue's rules: each hold once, and each grant once for
each wait it fell in, since it's judged against that wait's waiter.
